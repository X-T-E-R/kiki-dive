use crate::overlay::ReviewPrompt;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewOrigin {
    PhysicalHud,
    PhysicalShortcut,
    /// The desktop app window answered over local IPC.
    LocalUi,
}

/// Evidence for one presentation of a review. Only control can mint it after
/// checking physical HUD activation or an exclusively consumed shortcut.
///
/// ```compile_fail
/// use kiki_dive_runtime::control::{ReviewApproval, ReviewOrigin};
/// let _ = ReviewApproval {
///     review_id: 1,
///     presentation_id: 2,
///     origin: ReviewOrigin::PhysicalHud,
/// };
/// ```
pub struct ReviewApproval {
    review_id: u64,
    presentation_id: u64,
    origin: ReviewOrigin,
    proposal: ProposalOrigin,
    lease: Option<Box<LeaseToken>>,
}

impl ReviewApproval {
    pub fn review_id(&self) -> u64 {
        self.review_id
    }

    pub fn presentation_id(&self) -> u64 {
        self.presentation_id
    }

    pub fn origin(&self) -> ReviewOrigin {
        self.origin
    }

    pub(super) fn lease(&self) -> Option<&LeaseToken> {
        self.lease.as_deref()
    }
}

pub(super) struct PendingDirect {
    pub(super) request: divekit_contract::DesktopDirect,
    pub(super) reply: Reply<divekit_contract::DesktopDirectResponse>,
    pub(super) idempotency: Option<PendingIdempotency>,
    pub(super) valid_observation_id: Option<u64>,
}

/// A validated batch the user approves or refuses as a whole.
pub(super) struct PendingBatch {
    pub(super) reply: Destination,
    pub(super) source_observation_id: u64,
    pub(super) steps: Vec<desktop_ops::ValidatedBatchStep>,
}

pub(super) struct Pending {
    pub(super) approval_id: Uuid,
    pub prompt: ReviewPrompt,
    /// Unix milliseconds matching `prompt.deadline`, set once it can be answered.
    pub(super) expires_at_ms: Option<u64>,
    /// Foreground window when the action was proposed. Answering in the app
    /// window takes the focus away from it.
    pub(super) foreground: Option<String>,
    pub(super) caller: Option<Reply<ResultMsg>>,
    pub(super) queued: Duration,
    pub(super) batch: Option<PendingBatch>,
    pub update: Option<Update>,
    pub(super) pin: Option<ResolvedAction>,
    pub(super) origin: ProposalOrigin,
    pub(super) tool: Option<String>,
    pub(super) grant: Option<GrantLease>,
    pub(super) lease: Option<LeaseToken>,
    pub(super) withdrawn: bool,
    pub(super) direct: Option<PendingDirect>,
}

impl Pending {
    pub(super) fn new(
        prompt: ReviewPrompt,
        origin: ProposalOrigin,
        lease: Option<LeaseToken>,
    ) -> Self {
        Self {
            approval_id: Uuid::new_v4(),
            prompt,
            expires_at_ms: None,
            foreground: None,
            caller: None,
            queued: Duration::ZERO,
            batch: None,
            update: None,
            pin: None,
            origin,
            tool: None,
            grant: None,
            lease,
            withdrawn: false,
            direct: None,
        }
    }

    /// The operator timer starts only when the proposal can be answered.
    pub(super) fn arm(&mut self, timeout: Duration) {
        self.prompt.deadline = Instant::now() + timeout;
        self.expires_at_ms = std::time::SystemTime::now()
            .checked_add(timeout)
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|at| u64::try_from(at.as_millis()).ok());
    }

    pub(super) fn armed(&self) -> bool {
        self.expires_at_ms.is_some()
    }

    /// An outside caller is blocked on the answer, so refusing the action must
    /// not also take the session away from it.
    pub(super) fn has_waiting_caller(&self) -> bool {
        self.direct.is_some() || self.batch.is_some() || self.caller.is_some()
    }

    pub(super) fn describe(&self) -> crate::control::PendingApproval {
        let details = &self.prompt.details;
        crate::control::PendingApproval {
            approval_id: self.approval_id,
            action: details.action.clone(),
            target: details.target.clone(),
            application: details.application.clone(),
            effect: details.effect.clone(),
            steps: self.batch.as_ref().map_or_else(Vec::new, |batch| {
                batch.steps.iter().map(|step| step.action.clone()).collect()
            }),
            summary: details.summary(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    pub(super) fn withdraw(&mut self, id: Option<&str>) -> bool {
        // A model may withdraw its own proposal. The prompt belongs to the user.
        if let Some(tool) = &self.tool
            && id.is_none_or(|id| id == tool)
        {
            self.withdrawn = true;
            return true;
        }
        false
    }

    pub(super) fn matches_withdrawal(&self, tool: &ToolCall) -> bool {
        self.origin == tool.origin && self.tool.as_ref() == Some(&tool.command_id)
    }
}

static NEXT_PRESENTATION_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_presentation_id() -> u64 {
    NEXT_PRESENTATION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn on_display(action: &ResolvedAction, monitors: &[crate::desktop::MonitorInfo]) -> bool {
    let inside = |(x, y)| {
        action.bounds.contains(x, y)
            && (monitors.is_empty() || monitors.iter().any(|m| m.bounds.contains(x, y)))
    };
    match action.step {
        ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. }
        | ResolvedStep::Move(target) => inside(target.point),
        ResolvedStep::Drag { from, to } => inside(from.point) && inside(to.point),
        _ => true,
    }
}

impl Owner {
    pub(super) fn propose(&mut self, update: Update, mut reply: Destination, review_id: u64) {
        if !self.permits_lease_bound(&reply.origin, self.active_submit_lease.as_ref()) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        self.review_ctrl = false;
        self.status.state = Reviewing;
        self.status.review_id = Some(review_id);
        let original_bounds = if reply.caller.is_some() {
            self.client_observation.as_ref().or(self.last.as_ref())
        } else {
            self.last.as_ref()
        }
        .map(|o| o.bounds);
        // An overlay can outlive a session. Review numbers restart, presentations do not.
        let presentation_id = next_presentation_id();
        let mut work = self.work();
        work.capture_request = self.target_capture(&reply);
        let timeout = self.config.review_timeout;
        let prompt = ReviewPrompt {
            presentation_id,
            review_id,
            // The overlay needs an absolute bound even during its first draw.
            // The owner only arms the operator timer when the pin is ready.
            deadline: work.ctx.deadline,
            details: gate::details(&update),
        };
        self.pending = Some(Pending {
            update: Some(update.clone()),
            tool: reply.tool.take(),
            grant: reply.grant.take(),
            ..Pending::new(
                prompt.clone(),
                reply.origin.clone(),
                self.active_submit_lease.take(),
            )
        });
        let mut scene = self.scene();
        let context = self.hud_context();
        let on_hud = self.overlay.supports_confirmation();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.desktop.release_all_inputs()).await?;
                let frame = work.capture(work.capture_request.clone()).await?;
                scene.bounds = frame.bounds;
                let pin = match update {
                    Update::Ready(Action::Wait(delay)) => ResolvedAction::wait(&frame, delay),
                    _ => {
                        work.resolve(&update, &frame, original_bounds.unwrap_or(frame.bounds))
                            .await?
                    }
                };
                if !on_display(&pin, &frame.monitors) {
                    return Err(ControlError::InvalidRequest(
                        "Target outside captured display".into(),
                    ));
                }
                if on_hud {
                    work.present_review(scene, context, prompt, pin.preview(), timeout)
                        .await?;
                }
                Ok(pin)
            }
            .await;
            (work, Completion::Proposed(reply, result))
        }));
    }

    pub(super) async fn cancel_review(&mut self, id: u64) -> Result<(), ControlError> {
        if self.status.review_id != Some(id) {
            return Err(ControlError::InvalidRequest("No matching review".into()));
        }
        self.refuse_review(
            "confirmation_cancelled",
            "User cancelled the pending confirmation; the action was not executed",
        )
        .await
    }

    /// Tells the waiting caller, then returns the session to it. Without one the
    /// proposal came from our own assistant, which pauses for the user instead.
    pub(super) async fn refuse_review(
        &mut self,
        code: &str,
        hint: &str,
    ) -> Result<(), ControlError> {
        let waiting = self.pending.as_ref().is_some_and(Pending::has_waiting_caller);
        self.refuse_pending(code, hint);
        if !waiting {
            return self.interrupt(Paused).await;
        }
        if self.job.is_some() {
            self.end_refused(Ready).await;
            return Ok(());
        }
        self.pending = None;
        self.direct_review_job = None;
        self.active_direct_lease = None;
        self.status.review_id = None;
        self.status.state = self.idle_state();
        self.sync_boundary();
        self.finish_command();
        Ok(self.present().await?)
    }

    pub(super) fn finish_review(
        &mut self,
        approval: ReviewApproval,
        reply: Option<Destination>,
        result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        let outcome_result = result.map_err(Arc::new);
        // The original submitter has already received its Nack. The brain and
        // instant command consume the same message as an unreviewed action.
        let mut message = match &outcome_result {
            Ok(message) => message.clone(),
            Err(error) => ResultMsg::Failed(error.to_string()),
        };
        if let Some(mut run) = self.block.take()
            && let std::ops::ControlFlow::Break(block_msg) =
                run.advance(Ok(message.clone()), self.status.state)
        {
            message = block_msg;
        }
        if let Some(reply) = reply {
            self.respond(reply, Ok(message));
        }
        let _ = self.outcomes.send((approval.review_id(), outcome_result));
    }

    async fn refuse_withdrawn(&mut self, approval: ReviewApproval) {
        let _ = self.interrupt(Paused).await;
        self.finish_review(
            approval,
            None,
            Ok(ResultMsg::Failed(
                "Tool call cancelled before confirmation".into(),
            )),
        );
    }

    pub(super) async fn activate_review(&mut self, id: u64, origin: ReviewOrigin) {
        // Our own window took the focus to ask. Give it back before acting.
        let restore = |pending: &Pending| {
            (origin == ReviewOrigin::LocalUi)
                .then(|| pending.foreground.clone())
                .flatten()
        };
        if origin == ReviewOrigin::PhysicalShortcut
            && !self.desktop.capabilities().keyboard_confirmation
        {
            self.report_error("Keyboard confirmation unavailable. Click Confirm on the desktop.");
            return;
        }
        let requires_intervention =
            crate::control::requires_physical_monitor(&self.config.coexistence)
                || origin == ReviewOrigin::PhysicalShortcut;
        let Some(pending) = self.pending.as_ref().filter(|pending| {
            pending.prompt.review_id == id
                && Instant::now() < pending.prompt.deadline
                && self.permits_lease_bound(&pending.origin, pending.lease.as_ref())
                && (!requires_intervention || self.intervention_available())
        }) else {
            if self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.prompt.review_id == id && pending.has_waiting_caller())
            {
                let _ = self
                    .refuse_review(
                        "confirmation_expired",
                        "Confirmation is no longer valid; the action was not executed",
                    )
                    .await;
                return;
            }
            let _ = self.outcomes.send((
                id,
                Err(Arc::new(ControlError::InvalidRequest(
                    "No matching review".into(),
                ))),
            ));
            return;
        };
        // The first eligible activation owns recheck. Cancel remains independent.
        if self.job.is_some() {
            return;
        }
        if !pending.armed() {
            return;
        }
        let has_direct = pending.direct.is_some();
        let has_batch = pending.batch.is_some();
        let restore = restore(pending);
        let approval = ReviewApproval {
            review_id: id,
            presentation_id: pending.prompt.presentation_id,
            origin,
            proposal: pending.origin.clone(),
            lease: pending.lease.clone().map(Box::new),
        };
        if has_direct {
            let Some(pending) = self.pending.take() else {
                return;
            };
            let Some(direct) = pending.direct else {
                return;
            };
            let lease_id = pending.lease.as_ref().map(|lease| lease.lease_id);
            self.status.review_id = None;
            self.status.state = self.idle_state();
            self.sync_boundary();
            let _ = self.present().await;
            let ctx = desktop_ops::DirectContext {
                session_id: self.status.session_id.clone(),
                generation_id: self.status.generation_id,
                execution_epoch: self.authority.epoch(),
                scene_revision: self.status.scene_revision,
                execution_mode: crate::control::ExecutionMode::Standard,
                valid_observation_id: direct
                    .valid_observation_id
                    .filter(|observation_id| self.valid_observations.contains(observation_id)),
            };
            self.active_direct_lease = lease_id;
            self.start_direct_job(direct.reply, direct.request, ctx, direct.idempotency);
            return;
        }
        if has_batch {
            let Some(mut pending) = self.pending.take() else {
                return;
            };
            let Some(batch) = pending.batch.take() else {
                return;
            };
            self.status.review_id = None;
            self.active_submit_lease = pending.lease.take();
            self.run_core_batch(batch, Some(BatchApproval { restore }));
            return;
        }
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let Some(pin) = pending.pin.clone() else {
            return;
        };
        let baseline = (pin.observation_id, pin.bounds);
        let mut work = self.work();
        let mut scene = self.scene();
        scene.pill = PillState::Running;
        let context = self.hud_context();
        self.job = Some(Box::pin(async move {
            let result = async {
                if let Err(reason) = restore_foreground(&work.desktop, restore.as_deref()).await {
                    return Ok(Gate::Block(reason));
                }
                let Some(before) = work
                    .last
                    .clone()
                    .filter(|o| (o.observation_id, o.bounds) == baseline)
                else {
                    return Ok(Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into()));
                };
                let after = work.capture(work.capture_request.clone()).await?;
                if !on_display(&pin, &after.monitors) {
                    return Ok(Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into()));
                }
                let gate = gate::recheck(&before, &after);
                if gate == Gate::Allow {
                    work.wait(work.overlay.present_hud(scene, context)).await?;
                }
                Ok(gate)
            }
            .await;
            (work, Completion::Rechecked(approval, result))
        }));
    }

    async fn end_refused(&mut self, state: SessionState) {
        let microphone = (state == Ready).then(|| self.speech.take()).flatten();
        let _ = self.interrupt(state).await;
        self.keep_listening(microphone).await;
    }

    pub(super) async fn rechecked(
        &mut self,
        approval: ReviewApproval,
        result: Result<Gate, ControlError>,
    ) {
        let Some(pending) = self.pending.take() else {
            self.status.review_id = None;
            let _ = self.interrupt(Paused).await;
            self.finish_review(
                approval,
                None,
                Ok(ResultMsg::Failed("Review expired".into())),
            );
            return;
        };
        // A withdrawal can also arrive during the asynchronous screen capture.
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let Some(update) = pending.update else {
            let _ = self.interrupt(Paused).await;
            self.finish_review(
                approval,
                None,
                Ok(ResultMsg::Failed("Review expired".into())),
            );
            return;
        };
        let pending_lease = pending.lease.clone();
        let refused = if pending.caller.is_some() { Ready } else { Paused };
        let reply = Destination {
            tool: pending.tool,
            grant: pending.grant,
            caller: pending.caller,
            queued: pending.queued,
            ..Destination::new(pending.origin)
        };
        self.status.review_id = None;
        let Some(pin) = pending.pin else {
            self.end_refused(refused).await;
            self.finish_review(
                approval,
                Some(reply),
                Ok(ResultMsg::Failed("Review expired".into())),
            );
            return;
        };
        let requires_intervention =
            crate::control::requires_physical_monitor(&self.config.coexistence)
                || approval.origin() == ReviewOrigin::PhysicalShortcut;
        let result = match result {
            Ok(Gate::Allow)
                if self.permits_lease_bound(&approval.proposal, approval.lease())
                    && approval.proposal == reply.origin
                    && approval.lease() == pending_lease.as_ref()
                    && (!requires_intervention || self.intervention_available())
                    && approval.presentation_id() == pending.prompt.presentation_id
                    && Instant::now() < pending.prompt.deadline =>
            {
                self.status.state = Running;
                self.execute(update, reply, Some((approval, pin)));
                return;
            }
            Ok(Gate::Block(reason)) => Ok(ResultMsg::Failed(reason)),
            Ok(_) => Ok(ResultMsg::Failed("Review expired".into())),
            Err(err) => Err(err),
        };
        self.end_refused(refused).await;
        self.finish_review(approval, Some(reply), result);
    }
}

/// What the user already agreed to before a batch starts.
pub(super) struct BatchApproval {
    pub(super) restore: Option<String>,
}

async fn foreground(desktop: &Arc<dyn DesktopBackend>) -> Option<String> {
    if let Some(id) = desktop.foreground_window_id_hint() {
        return Some(id);
    }
    let frame = desktop.observe_passive(CaptureRequest::default()).await.ok()?;
    frame.active_window.map(|window| window.id)
}

/// Brings the window the user approved an action for back to the front.
/// Typing into whatever is focused instead would not be the approved action.
pub(super) async fn restore_foreground(
    desktop: &Arc<dyn DesktopBackend>,
    wanted: Option<&str>,
) -> Result<(), Reason> {
    let Some(wanted) = wanted else {
        return Ok(());
    };
    if foreground(desktop).await.as_deref() == Some(wanted) {
        return Ok(());
    }
    if desktop.focus_window_by_id(wanted).await.unwrap_or(false) {
        for _ in 0..30 {
            if foreground(desktop).await.as_deref() == Some(wanted) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    Err("The window this action was approved for is no longer in front. Nothing was executed".into())
}

impl Owner {
    /// The state between actions. An open microphone keeps the session listening.
    pub(super) fn idle_state(&self) -> SessionState {
        if self.speech.is_some() { Listening } else { Ready }
    }

    /// Whether anything can show a proposal to the local user and take an answer.
    pub(super) fn can_ask_user(&self) -> bool {
        self.overlay.supports_confirmation() || self.approvers.load(Ordering::Acquire) > 0
    }

    pub(super) async fn answer_approval(
        &mut self,
        approval_id: Uuid,
        approve: bool,
    ) -> Result<(), ControlError> {
        let Some(review_id) = self
            .pending
            .as_ref()
            .filter(|pending| pending.approval_id == approval_id && pending.armed())
            .map(|pending| pending.prompt.review_id)
        else {
            return Err(ControlError::InvalidRequest(
                "This approval is no longer pending".into(),
            ));
        };
        if approve {
            self.activate_review(review_id, ReviewOrigin::LocalUi).await;
            Ok(())
        } else {
            self.cancel_review(review_id).await
        }
    }

    /// Answers whoever waits for the pending proposal. The proposal itself is
    /// cleared by the state change that follows.
    pub(super) fn refuse_pending(&mut self, code: &str, hint: &str) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        let (direct, batch, caller) =
            (pending.direct.take(), pending.batch.take(), pending.caller.take());
        let refused = direct.is_some() || batch.is_some() || caller.is_some();
        if refused {
            self.active_submit_idempotency = None;
        }
        if let Some(direct) = direct {
            let outcome = desktop_ops::direct_review_refused_outcome(&direct.request, code, hint);
            let _ = direct
                .reply
                .send(Ok(divekit_contract::DesktopDirectResponse::Outcome(outcome)));
        }
        if let Some(batch) = batch {
            let receipt = desktop_ops::refused_batch_receipt(
                batch.source_observation_id,
                batch.steps.len(),
                self.desktop.held_inputs(),
                code,
                hint,
            );
            self.respond(batch.reply, Ok(ResultMsg::Batch(receipt)));
        }
        if let Some(caller) = caller {
            if let Some(grant) = self.pending.as_mut().and_then(|pending| pending.grant.take()) {
                self.authority.release(grant.id);
            }
            let _ = caller.send(Ok(ResultMsg::Failed(hint.into())));
        }
        refused
    }

    /// Shows a proposal that needs no screen capture first.
    pub(super) fn present_pending(&mut self) {
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        if !self.overlay.supports_confirmation() {
            pending.arm(self.config.review_timeout);
            return;
        }
        let prompt = pending.prompt.clone();
        let work = self.work();
        let scene = self.scene();
        let context = self.hud_context();
        let timeout = self.config.review_timeout;
        self.direct_review_job = Some(Box::pin(async move {
            work.present_review(scene, context, prompt, None, timeout).await
        }));
    }
}

/// One card for the whole batch, listing every step it will perform.
pub(super) fn batch_details(
    steps: &[desktop_ops::ValidatedBatchStep],
) -> Arc<crate::overlay::ReviewDetails> {
    const LISTED: usize = 8;
    let mut lines: Vec<String> = steps
        .iter()
        .take(LISTED)
        .map(|step| {
            let summary = desktop_ops::core_action_to_update(step.action.clone())
                .map_or_else(|_| "Action".into(), |update| gate::details(&update).summary());
            format!("{}. {summary}", step.index + 1)
        })
        .collect();
    if steps.len() > LISTED {
        lines.push(format!("and {} more", steps.len() - LISTED));
    }
    Arc::new(crate::overlay::ReviewDetails {
        action: crate::overlay::ReviewAction::Block { steps: steps.len() },
        target: None,
        application: None,
        display: None,
        effect: Some(lines.join("\n")),
    })
}
