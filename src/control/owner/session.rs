//! Owner transitions, execution authority and completed-turn records.
use super::*;
use crate::telemetry::history::{
    HistoryAction, HistoryDescriptor, HistoryPoint, HistoryStep, HistoryVersion,
};

pub(super) struct Turn {
    started: Instant,
    generation_id: u64,
    steps: Vec<HistoryStep>,
}

impl Owner {
    pub(super) fn proposal_origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            session_id: self.status.session_id.clone(),
            epoch: self.authority.epoch(),
            generation_id: self.status.generation_id,
            turn_id: self.turn_id + u64::from(self.turn.is_none()),
        }
    }

    pub(super) fn permits(&self, origin: &ProposalOrigin) -> bool {
        self.authority.permits(origin)
            && origin.session_id == self.status.session_id
            && origin.generation_id == self.status.generation_id
    }

    /// Verifies both proposal provenance and individual lease boundaries.
    ///
    /// When `lease` is present, it must match the currently active, unexpired
    /// lease on [`Authority`]. When a client-bound lease is active on
    /// [`Authority`], a proposal without that lease is also rejected.
    pub(super) fn permits_lease_bound(
        &self,
        origin: &ProposalOrigin,
        lease: Option<&LeaseToken>,
    ) -> bool {
        if !self.permits(origin) {
            return false;
        }
        let now = std::time::Instant::now();
        if let Some(token) = lease {
            return self.authority.permits_with_lease(origin, token, now).is_ok();
        }
        self.authority.active_lease_token(now).is_none()
    }

    pub(super) fn intervention_available(&self) -> bool {
        let caps = self.desktop.capabilities();
        caps.physical_input_monitoring && caps.intervention.is_some()
    }

    pub(super) fn require_monitor(&self) -> Result<(), ControlError> {
        if !crate::control::requires_physical_monitor(&self.config.coexistence) {
            return Ok(());
        }
        let acting = self.config.execution_mode <= ExecutionMode::StepConfirm
            && self.desktop.capabilities().input_injection;
        if self.monitor != MonitorState::Healthy || (acting && !self.intervention_available()) {
            return Err(
                DesktopError::Unavailable("Physical input monitor unavailable".into()).into(),
            );
        }
        Ok(())
    }

    pub(super) fn target_capture(&self, reply: &Destination) -> CaptureRequest {
        let mut request = self.config.capture.clone();
        if reply.caller.is_some()
            && let Some(frame) = &self.client_observation
            && !frame.monitors.is_empty()
        {
            request.monitor_id = frame
                .monitors
                .iter()
                .find(|m| m.bounds == frame.bounds)
                .map(|m| m.id.clone());
        }
        request
    }

    pub(super) async fn settle_turn(&mut self) {
        let was_running = self.status.state == Running;
        if was_running {
            if self.speech.is_some() {
                self.status.state = Listening;
            } else {
                self.status.state = Ready;
                self.listen();
            }
        }
        self.finish_command();
        if was_running
            && let Err(error) = self
                .overlay
                .finish_hud(self.scene(), self.hud_context())
                .await
        {
            self.report_error(error);
        }
    }

    pub(super) async fn reset_session(
        &mut self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        if self.pending.is_some() {
            return Ok(SessionResetOutcome::ReviewActive);
        }
        if matches!(
            self.overlay.active_trusted(),
            Some(crate::overlay::TrustedPresentation::AgentPermission { .. })
        ) {
            return Ok(SessionResetOutcome::AgentPermissionActive);
        }
        let next_state = match self.status.state {
            Paused | Terminated | Editing => self.status.state,
            _ if self.monitor != MonitorState::Healthy
                && crate::control::should_pause_on_monitor_failure(&self.config.coexistence) =>
            {
                Paused
            }
            _ => Ready,
        };
        let takeover = self.takeover_until;
        let drained = self.interrupt(next_state).await;
        self.takeover_until = takeover;
        drained?;
        self.spending_limit_reached();
        self.review_ctrl = false;
        self.command_acted = false;
        self.models
            .brain
            .retire_session(&self.status.session_id)
            .await;
        self.status.session_id = Uuid::new_v4().to_string();
        self.client_observation = None;
        self.valid_observations.clear();
        self.idempotency.clear();
        self.capture_request = self.config.capture.clone();
        self.sync_boundary();
        if next_state == Ready {
            self.listen();
        }
        Ok(SessionResetOutcome::Reset {
            session_id: self.status.session_id.clone(),
            reason,
        })
    }

    pub(super) async fn begin_edit(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if matches!(self.status.state, Terminated | Paused) {
            return Err(ControlError::Blocked(self.status.state));
        }
        self.interrupt(Editing).await
    }

    pub(super) fn cleanup_pending_error(&self) -> ControlError {
        ControlError::CleanupPending(Box::new(divekit_contract::StopReport {
            latched_epoch: self.authority.epoch(),
            applied_prefix: 0,
            in_flight_unknown: false,
            cleanup_confirmed: false,
            cleanup_error: self.last_cleanup_error.clone(),
        }))
    }

    fn spawn_cleanup_task(&mut self) -> oneshot::Receiver<Result<(), String>> {
        self.cleanup_seq = self.cleanup_seq.saturating_add(1);
        let seq = self.cleanup_seq;
        let desktop = self.desktop.clone();
        let done_tx = self.cleanup_done_tx.clone();
        let (fast_tx, fast_rx) = oneshot::channel();
        tokio::spawn(async move {
            let outcome = desktop.release_all_inputs().await.map_err(|e| e.to_string());
            let _ = fast_tx.send(outcome.clone());
            let _ = done_tx.send((seq, outcome));
        });
        fast_rx
    }

    async fn await_cleanup_until(
        &mut self,
        fast_rx: oneshot::Receiver<Result<(), String>>,
        deadline: Instant,
    ) -> Result<(), String> {
        match tokio::time::timeout_at(deadline, fast_rx).await {
            Ok(Ok(Ok(()))) => {
                self.cleanup_pending = false;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = None;
                self.feedback().all_released();
                Ok(())
            }
            Ok(Ok(Err(message))) => {
                self.cleanup_pending = true;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = Some(message.clone());
                Err(message)
            }
            Ok(Err(_)) => {
                let message = "Input cleanup task aborted".to_owned();
                self.cleanup_pending = true;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = Some(message.clone());
                Err(message)
            }
            Err(_) => {
                let message =
                    "Input cleanup still pending behind active synchronous desktop call".to_owned();
                self.cleanup_pending = true;
                self.cleanup_in_flight = true;
                self.last_cleanup_error = Some(message.clone());
                Err(message)
            }
        }
    }

    pub(super) async fn request_bounded_cleanup(&mut self) -> Result<(), String> {
        let fast_rx = self.spawn_cleanup_task();
        self.await_cleanup_until(fast_rx, Instant::now() + idempotency::STOP_CLEANUP_WAIT)
            .await
    }

    pub(super) async fn resume(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if self.status.state == Reviewing {
            return Err(ControlError::Blocked(Reviewing));
        }
        if self.cleanup_pending {
            if self.cleanup_in_flight {
                return Err(self.cleanup_pending_error());
            }
            if self.request_bounded_cleanup().await.is_err() {
                return Err(self.cleanup_pending_error());
            }
        }
        if matches!(self.status.state, Terminated | Paused | Editing) {
            self.authority.reactivate();
            self.browser_stop_hub.clear_stop(self.authority.epoch());
            self.status.state = Ready;
            self.sync_boundary();
            self.listen_afresh();
            self.present().await?;
        }
        Ok(())
    }

    pub(super) async fn apply_execution_mode(
        &mut self,
        mode: ExecutionMode,
    ) -> Result<(), ControlError> {
        let stricter = mode.is_stricter_than(self.config.execution_mode);
        self.config.execution_mode = mode;
        if stricter && matches!(self.status.state, Running | Reviewing) {
            self.interrupt(Paused).await
        } else {
            if self.dialogue.as_ref().is_some_and(|brain| brain.dormant) {
                self.dialogue = None;
            }
            Ok(())
        }
    }

    pub(super) async fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.partial(String::new());
            self.speech = None;
            self.speech_health.reset();
            if self.status.state == Listening {
                self.status.state = Ready;
                if let Err(error) = self.present().await {
                    self.report_error(error);
                }
            }
        } else if self.status.state == Ready {
            self.listen_afresh();
            if self.status.state == Listening
                && let Err(error) = self.present().await
            {
                self.report_error(error);
            }
        }
    }

    pub(super) fn clear_playback(&mut self) {
        self.playback = None;
        self.playing_turn = None;
        #[cfg(feature = "audio")]
        if let Some(gate) = &self.runtime.duplex_gate {
            gate.set_playback_active(false);
        }
    }

    pub(super) fn cancel_work(&mut self) {
        self.active_command = None;
        self.active_submit_owner = None;
        self.active_submit_command_id = None;
        self.review_observation = None;
        std::mem::take(&mut self.token).cancel();
    }

    /// Cancels only the currently executing command when its owner and optional
    /// command_id match, drains it so its grant releases immediately, and
    /// leaves the session in `Ready` for subsequent sibling commands.
    pub(super) async fn cancel_active_command(
        &mut self,
        owner: Option<GrantOwner>,
        command_id: Option<String>,
    ) -> Result<bool, ControlError> {
        if self.job.is_none() {
            return Ok(false);
        }
        if let Some(expected_owner) = owner {
            let current_owner = self
                .active_submit_owner
                .or_else(|| self.authority.current_owner());
            if current_owner.is_some_and(|active| active != expected_owner) {
                return Ok(false);
            }
        }
        if let Some(expected_id) = command_id.as_deref()
            && self
                .active_submit_command_id
                .as_deref()
                .is_some_and(|active_id| active_id != expected_id)
        {
            return Ok(false);
        }
        self.cancel_work();
        let drained = self
            .drain_cancelled(false, ModelError::Cancelled.into())
            .await;
        self.reset_active_job_progress();
        if self.status.state == Running {
            self.status.state = Ready;
        }
        if drained.is_err() && self.status.state != Terminated {
            self.status.state = Paused;
        }
        self.sync_boundary();
        self.finish_command();
        if self.status.state != Running {
            let _ = self.present().await;
        }
        drained.map(|()| true)
    }

    pub(super) fn clear_turn(&mut self) {
        self.stop_preview();
        self.partial(String::new());
        self.cancel_work();
        self.audio_queue.clear();
        self.clear_playback();
        self.hud_command = None;
        self.instant_turn = false;
        self.takeover_until = None;
        self.status.generation_id += 1;
    }

    pub(super) fn retire_generation(&mut self) {
        self.clear_turn();
        self.dialogue = None;
        self.speech = None;
    }

    pub(super) fn report_error(&self, error: impl std::fmt::Display) {
        let _ = self.events.send(SessionEvent::Error(error.to_string()));
    }

    pub(super) async fn pause_with_error(&mut self, error: impl std::fmt::Display) {
        self.report_error(error);
        self.record_outcome(CommandOutcome::Failed);
        let _ = self.interrupt(Paused).await;
    }

    /// Call around an interruption that only ends a caller's work: the user did
    /// not ask to stop listening.
    pub(super) async fn keep_listening(&mut self, microphone: Option<Microphone>) {
        if self.status.state == Ready && microphone.is_some() {
            self.speech = microphone;
            self.status.state = Listening;
            self.sync_boundary();
            let _ = self.present().await;
        }
    }

    pub(super) async fn interrupt(&mut self, state: SessionState) -> Result<(), ControlError> {
        let cause = if blocked(state) {
            ControlError::Blocked(state)
        } else {
            ModelError::Cancelled.into()
        };
        self.interrupt_with(state, cause).await
    }

    pub(super) fn status_snapshot(&mut self) -> ControlStatus {
        self.status.execution_epoch = self.authority.epoch();
        self.status.grant_owner = self.authority.owner(Instant::now().into());
        self.status.clone()
    }

    // The destination state alone cannot distinguish an explicit model
    // cancellation from a blocked desktop or a failed transport.
    pub(super) async fn interrupt_with(
        &mut self,
        state: SessionState,
        cause: ControlError,
    ) -> Result<(), ControlError> {
        if matches!(state, Paused | Terminated | Editing) {
            let latched_epoch = self.authority.revoke();
            if state == Terminated {
                self.browser_stop_hub.latch_stop(latched_epoch);
            } else {
                self.browser_stop_hub.cancel_all_active();
            }
            self.voice_grant = None;
        } else {
            self.browser_stop_hub.cancel_all_active();
        }
        self.active_submit_lease = None;
        self.active_submit_idempotency = None;
        let leaving_running = self.status.state == Running && state == Listening;
        self.overlay.invalidate_feedback(self.status.generation_id);
        self.retire_generation();
        self.status.scene_revision += 1;
        self.status.state = state;
        self.status.review_id = None;
        self.refuse_pending(
            "cancelled",
            "The session was interrupted before approval; the action was not executed",
        );
        self.direct_review_job = None;
        if let Some(pending) = &self.pending {
            if let Some(lease) = pending.grant {
                self.authority.release(lease.id);
            }
            if pending.pin.is_some() {
                self.block = None;
            }
        }
        self.pending = None;
        self.status.observation_id = None;
        self.last = None;
        self.client_observation = None;
        self.valid_observations.clear();
        self.shapes.clear();
        self.idempotency.clear();
        self.sync_boundary();
        let drained = self.drain_cancelled(true, cause).await;
        self.reset_active_job_progress();
        self.record_outcome(if state == Terminated {
            CommandOutcome::Stopped
        } else {
            CommandOutcome::Cancelled
        });
        if drained.is_err() && state != Terminated {
            if self.authority.is_active() {
                let _ = self.authority.revoke();
                self.browser_stop_hub.cancel_all_active();
            }
            self.status.state = Paused;
            self.sync_boundary();
        }
        self.finish_command();
        // A replacement command draws Running in its cancellable capture job.
        if self.status.state != Running {
            self.present()
                .await
                .inspect_err(|error| self.report_error(error))?;
        }
        if leaving_running {
            self.takeover_until = Some(Instant::now());
        }
        drained
    }

    /// Bounded high-priority Stop used by the unified E1 control surface:
    /// latches state & epoch immediately, drains a responsive in-flight job
    /// within [`idempotency::STOP_CLEANUP_WAIT`], reports exact applied prefix
    /// and in-flight unknown status, and runs backend input release with a
    /// bounded wait while leaving unresolved cleanup gated until confirmed.
    pub(super) async fn interrupt_with_report(
        &mut self,
        state: SessionState,
    ) -> divekit_contract::StopReport {
        let pre_cancel_applied = self.active_job_applied.load(Ordering::Acquire);
        let pre_cancel_in_flight = self.active_job_in_flight.load(Ordering::Acquire);
        let latches_stop = state == Terminated;
        let revokes_authority = matches!(state, Paused | Terminated | Editing);
        let latched_epoch = if revokes_authority {
            self.voice_grant = None;
            self.authority.revoke()
        } else {
            self.authority.epoch()
        };
        if latches_stop {
            self.browser_stop_hub.latch_stop(latched_epoch);
        } else {
            self.browser_stop_hub.cancel_all_active();
        }
        self.active_submit_lease = None;
        self.active_submit_idempotency = None;
        self.overlay.invalidate_feedback(self.status.generation_id);
        self.retire_generation();
        self.status.scene_revision += 1;
        self.status.state = state;
        self.status.review_id = None;
        self.refuse_pending(
            "cancelled",
            "The session was interrupted before approval; the action was not executed",
        );
        self.direct_review_job = None;
        if let Some(pending) = &self.pending {
            if let Some(lease) = pending.grant {
                self.authority.release(lease.id);
            }
            if pending.pin.is_some() {
                self.block = None;
            }
        }
        self.pending = None;
        self.status.observation_id = None;
        self.last = None;
        self.client_observation = None;
        self.valid_observations.clear();
        self.shapes.clear();
        self.idempotency.clear();
        self.sync_boundary();
        let _ = self.events.send(SessionEvent::State(state));

        let cause = if blocked(state) {
            ControlError::Blocked(state)
        } else {
            ModelError::Cancelled.into()
        };
        let deadline = Instant::now() + idempotency::STOP_CLEANUP_WAIT;
        let cleanup_rx = self.spawn_cleanup_task();
        if let Some(audio) = self.audio.clone() {
            tokio::spawn(async move {
                let _ = audio.flush_playback().await;
            });
        }
        if let Some(job) = self.job.take() {
            match tokio::time::timeout_at(deadline, job).await {
                Ok((work, completion)) => {
                    self.finish_cancelled_job(work, completion, cause);
                }
                Err(_) => {
                    self.fail_active_caller(cause);
                }
            }
        }
        let applied_prefix = pre_cancel_applied.max(self.active_job_applied.load(Ordering::Acquire));
        let in_flight_unknown = pre_cancel_in_flight && applied_prefix == pre_cancel_applied;
        self.reset_active_job_progress();

        let cleanup = self.await_cleanup_until(cleanup_rx, deadline).await;
        if let Err(error) = &cleanup {
            self.record_outcome(CommandOutcome::Failed);
            self.report_error(error);
        }
        self.record_outcome(if state == Terminated {
            CommandOutcome::Stopped
        } else {
            CommandOutcome::Cancelled
        });
        self.finish_command();
        if self.status.state != Running {
            let _ = self
                .present()
                .await
                .inspect_err(|error| self.report_error(error));
        }

        divekit_contract::StopReport {
            latched_epoch,
            applied_prefix,
            in_flight_unknown,
            cleanup_confirmed: cleanup.is_ok(),
            cleanup_error: cleanup.err(),
        }
    }

    fn finish_cancelled_job(
        &mut self,
        work: Work,
        completion: Completion,
        interrupted: ControlError,
    ) {
        self.record_work(&work);
        // Withdrawal suppresses the tool response, not the grant holder's outcome.
        if !matches!(completion, Completion::Observed(..)) {
            self.record_outcome(match interrupted {
                ControlError::Blocked(Terminated) => CommandOutcome::Stopped,
                ControlError::Model(ModelError::Cancelled) => CommandOutcome::Cancelled,
                _ => CommandOutcome::Failed,
            });
        }
        match completion {
            Completion::Submitted(
                mut reply,
                approval,
                Ok(message @ ResultMsg::AppliedUnverified { .. }),
            ) => {
                // The input already landed. Keep its receipt for the local
                // caller or reviewer, but do not answer a withdrawn tool.
                self.record_outcome(CommandOutcome::AppliedUnverified);
                self.last = None;
                self.client_observation = None;
                self.status.observation_id = None;
                reply.tool = None;
                self.finish_step(reply, approval, Ok(message));
            }
            Completion::Admitted(mut reply, _, _)
            | Completion::Proposed(mut reply, _)
            | Completion::Submitted(mut reply, None, ..)
            | Completion::Annotated(mut reply, _, _) => {
                // A withdrawn call must never receive tool feedback.
                reply.tool = None;
                self.finish_step(reply, None, Err(interrupted));
            }
            Completion::Rechecked(approval, _) => {
                self.finish_review(approval, None, Err(interrupted));
            }
            Completion::Submitted(mut reply, Some(approval), ..) => {
                reply.tool = None;
                self.finish_review(approval, Some(reply), Err(interrupted));
            }
            Completion::Prompt(_, reply, _) => {
                if let Some(reply) = reply {
                    let _ = reply.send(Err(interrupted));
                }
            }
            Completion::Observed(_, reply, _) => {
                let _ = reply.send(Err(interrupted));
            }
        }
    }

    pub(super) async fn drain_cancelled(
        &mut self,
        flush_playback: bool,
        interrupted: ControlError,
    ) -> Result<(), ControlError> {
        // Poll cancellation while releasing. An in-flight apply may still hold
        // the backend lock that release_all_inputs needs. A hidden HUD also
        // needs its paired restore before we present the new state.
        let job = self.job.take();
        let (drained, released, flushed) = tokio::join!(
            async move {
                match job {
                    Some(job) => Some(job.await),
                    None => None,
                }
            },
            self.desktop.release_all_inputs(),
            async {
                if flush_playback && let Some(audio) = &self.audio {
                    audio.flush_playback().await?;
                }
                Ok::<_, AudioError>(())
            }
        );
        if let Some((work, completion)) = drained {
            self.finish_cancelled_job(work, completion, interrupted);
        }
        match &released {
            Ok(()) => {
                self.cleanup_pending = false;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = None;
            }
            Err(error) => {
                self.cleanup_pending = true;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = Some(error.to_string());
                self.record_outcome(CommandOutcome::Failed);
                self.report_error(error);
            }
        }
        if let Err(error) = &flushed {
            self.record_outcome(CommandOutcome::Failed);
            self.report_error(error);
        }
        released?;
        flushed?;
        Ok(())
    }

    // Successful stream completion cannot upgrade a failed or unverified action.
    pub(super) fn record_outcome(&mut self, outcome: CommandOutcome) {
        fn merge(current: &mut CommandOutcome, outcome: CommandOutcome) {
            match (*current, outcome) {
                (CommandOutcome::AppliedUnverified, _) => {}
                (_, CommandOutcome::AppliedUnverified) => *current = outcome,
                (CommandOutcome::Stopped, _) => {}
                (_, CommandOutcome::Stopped) => *current = outcome,
                (CommandOutcome::Failed, _) => {}
                (_, CommandOutcome::Completed) => {}
                _ => *current = outcome,
            }
        }
        merge(&mut self.turn_outcome, outcome);
        if let Some((_, current)) = &mut self.terminal {
            merge(current, outcome);
        }
    }

    pub(super) fn begin_turn(&mut self) {
        if self.turn.is_none() {
            self.turn = Some(Turn {
                started: Instant::now(),
                generation_id: self.status.generation_id,
                steps: Vec::new(),
            });
            self.dry_run_steps.clear();
            self.active_step = None;
            self.turn_id += 1;
            self.turn_outcome = CommandOutcome::Completed;
        }
    }

    pub(super) fn acquire_voice_grant(&mut self) -> Result<(), ControlError> {
        if self.voice_grant.is_none() {
            self.voice_grant = Some(
                self.authority
                    .acquire(GrantOwner::Voice, None, Instant::now().into())
                    .map_err(ControlError::Busy)?,
            );
        }
        Ok(())
    }

    pub(super) fn release_voice_grant(&mut self) {
        if let Some(lease) = self.voice_grant.take() {
            self.authority.release(lease.id);
        }
    }

    fn usage_delta(&mut self) -> crate::models::brain::Usage {
        let current = self.models.brain.usage();
        let prev = self.last_usage;
        self.last_usage = current;
        if current.input_tokens < prev.input_tokens || current.output_tokens < prev.output_tokens {
            current
        } else {
            crate::models::brain::Usage {
                input_tokens: current.input_tokens - prev.input_tokens,
                text_input_tokens: current
                    .text_input_tokens
                    .saturating_sub(prev.text_input_tokens),
                image_input_tokens: current
                    .image_input_tokens
                    .saturating_sub(prev.image_input_tokens),
                audio_input_tokens: current
                    .audio_input_tokens
                    .saturating_sub(prev.audio_input_tokens),
                cached_input_tokens: current
                    .cached_input_tokens
                    .saturating_sub(prev.cached_input_tokens),
                cached_text_input_tokens: current
                    .cached_text_input_tokens
                    .saturating_sub(prev.cached_text_input_tokens),
                cached_image_input_tokens: current
                    .cached_image_input_tokens
                    .saturating_sub(prev.cached_image_input_tokens),
                cached_audio_input_tokens: current
                    .cached_audio_input_tokens
                    .saturating_sub(prev.cached_audio_input_tokens),
                output_tokens: current.output_tokens - prev.output_tokens,
                text_output_tokens: current
                    .text_output_tokens
                    .saturating_sub(prev.text_output_tokens),
                audio_output_tokens: current
                    .audio_output_tokens
                    .saturating_sub(prev.audio_output_tokens),
                retries: current.retries.saturating_sub(prev.retries),
                images_sent: current.images_sent.saturating_sub(prev.images_sent),
                frames_skipped: current.frames_skipped.saturating_sub(prev.frames_skipped),
                rotations: current.rotations.saturating_sub(prev.rotations),
            }
        }
    }

    pub(super) fn finish_command(&mut self) {
        self.active_submit_owner = None;
        self.active_submit_command_id = None;
        self.release_voice_grant();
        let turn = self.turn.take();
        self.dry_run_steps.clear();
        self.active_step = None;
        let delta = self.usage_delta();
        let bytes_avoided = std::mem::take(&mut self.bytes_avoided);
        let has_usage = delta != crate::models::brain::Usage::default()
            || bytes_avoided != 0;
        if (turn.is_some() || has_usage)
            && let Some((sink, provider, model)) = self.runtime.telemetry.clone()
        {
            match Uuid::parse_str(&self.status.session_id) {
                Ok(session_id) => {
                    let timestamp_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    let turn_id = self.turn_id;
                    let state = self.status.state;
                    let finished = Instant::now();
                    tokio::task::spawn_blocking(move || {
                        if has_usage {
                            let record = crate::telemetry::UsageRecord::from_brain_usage(
                                timestamp_ms,
                                "brain",
                                provider,
                                model,
                                delta,
                                bytes_avoided,
                                // The stored record keeps the field; nothing counts it.
                                0,
                            );
                            if let Err(error) =
                                sink.record(crate::telemetry::TelemetryEvent::Usage(record))
                            {
                                tracing::warn!(%error, "Failed to record usage telemetry");
                            }
                        }
                        if let Some(turn) = turn {
                            let Ok(steps) =
                                crate::telemetry::history::HistorySteps::try_from(turn.steps)
                            else {
                                tracing::warn!("Skipping non-monotonic history telemetry");
                                return;
                            };
                            let record = crate::telemetry::HistoryRecord {
                                timestamp_ms,
                                session_id,
                                generation_id: turn.generation_id,
                                turn_id,
                                state,
                                elapsed_ms: finished.duration_since(turn.started).as_millis()
                                    as u64,
                                steps,
                            };
                            if let Err(error) =
                                sink.record(crate::telemetry::TelemetryEvent::History(record))
                            {
                                tracing::warn!(%error, "Failed to record history telemetry");
                            }
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "Skipping telemetry: invalid session identifier");
                }
            }
        }
        let had_command = self.command_origin.take().is_some();
        let outcome = std::mem::replace(&mut self.turn_outcome, CommandOutcome::Completed);
        if let Some((reply, outcome)) = self.terminal.take() {
            self.overlay.set_companion_outcome(outcome);
            let _ = reply.send(Ok(outcome));
        } else if had_command {
            self.overlay.set_companion_outcome(outcome);
        }
    }

    pub(super) fn record_work(&mut self, work: &Work) {
        if let Some(step) = &mut self.active_step
            && work.location.is_some()
        {
            step.location = work.location;
        }
    }

    fn push_history_step(
        &mut self,
        step: Step,
        dry_run: bool,
        result: &Result<ResultMsg, ControlError>,
    ) {
        let Some(turn) = self.turn.as_mut() else {
            tracing::warn!("Dropping history step without an active turn");
            return;
        };
        let offset_ms = turn.started.elapsed().as_millis() as u64;
        let (display_ref, descriptor) = step
            .location
            .map_or((0, HistoryDescriptor::NonSpatial), |p| {
                (p.display_ref, p.descriptor)
            });
        turn.steps.push(HistoryStep {
            version: HistoryVersion::V1,
            action: step.action,
            descriptor,
            display_ref,
            offset_ms,
            disposition: step_disposition(result),
            confirmed: step.confirmed,
            dry_run,
        });
    }

    pub(super) fn finalize_active_step(&mut self, result: &Result<ResultMsg, ControlError>) {
        if let Some(step) = self.active_step.take() {
            self.push_history_step(step, false, result);
        }
    }

    pub(super) fn flush_dry_run_steps(&mut self, result: &Result<ResultMsg, ControlError>) {
        for step in std::mem::take(&mut self.dry_run_steps) {
            self.push_history_step(step, true, result);
        }
    }
}

pub(super) struct Step {
    action: HistoryAction,
    pub location: Option<Location>,
    confirmed: bool,
}

impl Step {
    pub(super) fn new(update: &Update, confirmed: bool) -> Option<Self> {
        use HistoryAction as A;
        let action = match update {
            Update::Ready(Action::Move { .. }) => A::Move,
            Update::Ready(Action::Click { .. } | Action::MouseDown { .. } | Action::MouseUp { .. }) => A::Click,
            Update::Ready(Action::Drag { .. }) => A::Drag,
            Update::Ready(Action::Scroll { .. }) => A::Scroll,
            Update::Ready(Action::Key { .. } | Action::KeyDown { .. } | Action::KeyUp { .. }) => A::Key,
            Update::Ready(Action::Text(_)) => A::Text,
            Update::Ready(Action::Wait(_)) => A::Wait,
            Update::Ready(Action::Inspect { .. }) => A::Inspect,
            Update::SemanticAction { intent, .. } => match intent.to_ascii_lowercase().as_str() {
                "open_url" | "launch_app" => A::Launch,
                "focus_window" => A::Focus,
                "clipboard_paste" => A::Text,
                "click" => A::Click,
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            action,
            location: None,
            confirmed,
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::control) struct Location {
    display_ref: u32,
    descriptor: HistoryDescriptor,
}

impl Location {
    pub(in crate::control) fn new(
        frame: &Observation,
        from: Option<(i32, i32)>,
        to: (i32, i32),
    ) -> Result<Self, DesktopError> {
        let mut displays: Vec<_> = frame.monitors.iter().collect();
        displays.sort_by_key(|m| (m.bounds.x, m.bounds.y, &m.id));
        let display = |(x, y)| {
            if frame.bounds.contains(x, y) {
                if displays.is_empty() {
                    return Ok((0, frame.bounds));
                }
                if let Some((index, monitor)) = displays
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.bounds.contains(x, y))
                {
                    return Ok((index as u32, monitor.bounds));
                }
            }
            Err(DesktopError::InvalidInput(
                "Target outside active displays".into(),
            ))
        };
        let (display_ref, bounds) = display(to)?;
        let point = |bounds, (x, y)| {
            let p = NormPoint::from_pixel(bounds, x, y)?;
            HistoryPoint::try_from([p.x, p.y]).map_err(|e| DesktopError::InvalidInput(e.into()))
        };
        // V1 has one display index. Points are display-local, while both
        // endpoints of a drag use the desktop union, including cross-display drags.
        let descriptor = if let Some(from) = from {
            display(from)?;
            let union = if frame.monitors.is_empty() {
                frame.bounds
            } else {
                crate::desktop::CoordinateMapper::new(frame.monitors.clone())?.bounds(None)?
            };
            HistoryDescriptor::Vector {
                from: point(union, from)?,
                to: point(union, to)?,
            }
        } else {
            HistoryDescriptor::Point(point(bounds, to)?)
        };
        Ok(Self {
            display_ref,
            descriptor,
        })
    }
}

fn step_disposition(
    result: &Result<ResultMsg, ControlError>,
) -> crate::telemetry::history::HistoryDisposition {
    use crate::telemetry::history::HistoryDisposition as D;
    match result {
        Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
            D::Planned
        }
        Ok(ResultMsg::Executed { .. } | ResultMsg::Block(BlockOutcome::Completed { .. })) => {
            D::Executed
        }
        Ok(ResultMsg::Batch(receipt)) => {
            if receipt
                .items
                .iter()
                .all(|i| i.outcome == divekit_contract::StepOutcome::Planned)
            {
                D::Planned
            } else if receipt
                .items
                .iter()
                .all(|i| i.outcome == divekit_contract::StepOutcome::Executed)
            {
                D::Executed
            } else if receipt
                .items
                .iter()
                .any(|i| i.outcome == divekit_contract::StepOutcome::Interrupted)
            {
                D::Cancelled
            } else {
                D::Failed
            }
        }
        Ok(ResultMsg::Verified(ev)) => match ev.verdict {
            Verdict::Confirmed { .. } => D::Verified,
            Verdict::Uncertain { .. } => D::AppliedUnverified,
            Verdict::Contradicted { .. } => D::Failed,
        },
        Ok(ResultMsg::AppliedUnverified { .. }) => D::AppliedUnverified,
        Ok(ResultMsg::Nack { .. }) => D::Blocked,
        Ok(ResultMsg::Failed(_)) | Ok(ResultMsg::Block(BlockOutcome::Aborted { .. })) => D::Failed,
        Err(ControlError::Blocked(_)) => D::Blocked,
        Err(ControlError::Model(ModelError::Cancelled)) => D::Cancelled,
        Err(_) => D::Failed,
    }
}
