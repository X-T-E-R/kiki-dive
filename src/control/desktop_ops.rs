//! Deterministic `CoreAction -> Primitive` translation, flat batch validation
//! and execution cursor, and shared `ObserveView` rendering used identically by
//! Form A (`CoreOwner`) and Form B (`Owner`).
//!
//! Compiled unconditionally (never gated on `byok`) so Form A stays free of
//! model/recording/browser/vision dependencies.

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use cua_contract::{
    BatchCleanup, BatchReceipt, CoexistencePolicy, CoreAction, Envelope, ExecutionEpoch,
    ExecutionReceipt, HeldInputs, MAX_BATCH_STEPS, NormPoint, ObservationMeta as WireObservationMeta,
    ObserveViewRequest, Primitive, StepOutcome, StepReceipt, Target,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    control::ActionPacing,
    desktop::{DesktopBackend, DesktopError, Observation},
    frame::{SourceFrameError, build_wire_observation_meta},
};

/// Runs a desktop accessibility summary inside the Win32 snapshot scope when
/// compiled for the Windows Form B host, so returned tokens bind the session,
/// generation, execution epoch, and observation.
pub(crate) async fn accessibility_summary_with_scope(
    desktop: &Arc<dyn DesktopBackend>,
    window_id: Option<&str>,
    config: cua_contract::EffectiveA11yConfig,
    scope: Option<(String, u64, ExecutionEpoch, Option<u64>)>,
) -> cua_contract::AxSummary {
    #[cfg(all(target_os = "windows", feature = "byok"))]
    {
        if let Some((session_id, generation_id, execution_epoch, observation_id)) = scope {
            let scope = crate::desktop::win32::a11y_host::ExecutionScope {
                session_id,
                generation_id,
                execution_epoch,
                observation_id,
            };
            return crate::desktop::win32::a11y_host::with_snapshot_scope(
                scope,
                desktop.accessibility_summary_with_config(window_id, config),
            )
            .await;
        }
    }
    let _ = &scope;
    desktop.accessibility_summary_with_config(window_id, config).await
}

/// Deterministic expansion of one elementary [`CoreAction`].
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedCoreOp {
    Inspect,
    Wait(Duration),
    ReleaseAll,
    Primitives(Vec<Primitive>),
}

/// Validates and lowers one elementary [`CoreAction`] into a deterministic
/// scheduling op or primitive sequence.
pub fn core_action_to_primitive(action: &CoreAction) -> Result<ResolvedCoreOp, String> {
    let grounded = |field: &str, t: &Target| -> Result<NormPoint, String> {
        match t {
            Target::Point(p) => {
                if !p.x.is_finite()
                    || !p.y.is_finite()
                    || !(0.0..=1.0).contains(&p.x)
                    || !(0.0..=1.0).contains(&p.y)
                {
                    return Err(format!("{field}.point ({}, {}) must be finite in [0, 1]", p.x, p.y));
                }
                Ok(*p)
            }
            Target::Query(q) => Err(format!("Query target '{q}' requires visual grounding (byok feature)")),
        }
    };
    match action {
        CoreAction::Move { target } => Ok(ResolvedCoreOp::Primitives(vec![Primitive::Move {
            point: grounded("target", target)?,
        }])),
        CoreAction::Click { target, button, count } => {
            if *count == 0 {
                return Err("Click count must be >= 1".into());
            }
            Ok(ResolvedCoreOp::Primitives(vec![Primitive::Click {
                point: grounded("target", target)?,
                button: *button,
                count: *count,
            }]))
        }
        CoreAction::MouseDown { target, button } => {
            let mut prims = Vec::with_capacity(2);
            if let Some(target) = target {
                prims.push(Primitive::Move {
                    point: grounded("target", target)?,
                });
            }
            prims.push(Primitive::Press { button: *button });
            Ok(ResolvedCoreOp::Primitives(prims))
        }
        CoreAction::MouseUp { target, button } => {
            let mut prims = Vec::with_capacity(2);
            if let Some(target) = target {
                prims.push(Primitive::Move {
                    point: grounded("target", target)?,
                });
            }
            prims.push(Primitive::Release { button: *button });
            Ok(ResolvedCoreOp::Primitives(prims))
        }
        CoreAction::Drag { from, to } => Ok(ResolvedCoreOp::Primitives(vec![Primitive::Drag {
            from: grounded("from", from)?,
            to: grounded("to", to)?,
            button: cua_contract::MouseButton::Left,
        }])),
        CoreAction::Scroll { target, delta } => {
            if *delta == 0 || !(-1000..=1000).contains(delta) {
                return Err("scroll.delta must be a nonzero integer in [-1000, 1000]".into());
            }
            Ok(ResolvedCoreOp::Primitives(vec![Primitive::Scroll {
                target: grounded("target", target)?,
                delta: *delta,
            }]))
        }
        CoreAction::Key { chord } => {
            if chord.is_empty() || chord.iter().any(|k| k.trim().is_empty()) {
                return Err("Key chord must contain non-empty key names".into());
            }
            let normalized = chord
                .iter()
                .map(|k| if k == "\x08" { "Backspace".into() } else { k.clone() })
                .collect();
            Ok(ResolvedCoreOp::Primitives(vec![Primitive::Key { chord: normalized }]))
        }
        CoreAction::KeyDown { key } => {
            if key.trim().is_empty() {
                return Err("Key must be non-empty".into());
            }
            Ok(ResolvedCoreOp::Primitives(vec![Primitive::KeyDown {
                key: key.clone(),
            }]))
        }
        CoreAction::KeyUp { key } => {
            if key.trim().is_empty() {
                return Err("Key must be non-empty".into());
            }
            Ok(ResolvedCoreOp::Primitives(vec![Primitive::KeyUp { key: key.clone() }]))
        }
        CoreAction::ReleaseAll => Ok(ResolvedCoreOp::ReleaseAll),
        CoreAction::Text(text) => {
            if text.is_empty() {
                return Err("Text must not be empty".into());
            }
            if text == "\x08" {
                Ok(ResolvedCoreOp::Primitives(vec![Primitive::Key {
                    chord: vec!["Backspace".into()],
                }]))
            } else {
                Ok(ResolvedCoreOp::Primitives(vec![Primitive::Text(text.clone())]))
            }
        }
        CoreAction::Inspect { target: None } => Ok(ResolvedCoreOp::Inspect),
        CoreAction::Inspect { target: Some(_) } => {
            Err("Targeted inspect requires visual grounding (byok feature)".into())
        }
        CoreAction::WaitMs(ms) => {
            let dur = Duration::from_millis(*ms);
            if Instant::now().checked_add(dur).is_none() {
                return Err("WaitMs duration overflows instant".into());
            }
            Ok(ResolvedCoreOp::Wait(dur))
        }
        CoreAction::Stop => Err("Stop must be handled on the high-priority control lane".into()),
        CoreAction::Batch { .. } => Err("Nested CoreAction::Batch is not permitted".into()),
    }
}

/// Validates batch envelope header fields shared by all batches: non-empty
/// `command_id` and nonzero `seq`.
pub fn validate_batch_envelope_header(envelope: &Envelope) -> Result<(), String> {
    if envelope.command_id.trim().is_empty() {
        return Err("Batch submission requires a non-empty command_id".into());
    }
    if envelope.seq == 0 {
        return Err("Batch submission requires a non-zero seq".into());
    }
    Ok(())
}

/// Validates batch envelope requirements: non-empty `command_id`, nonzero `seq`,
/// and explicit nonzero `observation_id`.
pub fn validate_batch_envelope(envelope: &Envelope) -> Result<u64, String> {
    validate_batch_envelope_header(envelope)?;
    match envelope.observation_id {
        Some(id) if id > 0 => Ok(id),
        _ => Err("Batch submission requires an explicit non-zero observation_id".into()),
    }
}

/// One validated elementary step ready for sequential execution inside a batch.
#[derive(Clone, Debug)]
pub struct ValidatedBatchStep {
    pub index: usize,
    pub action: CoreAction,
    pub op: ResolvedCoreOp,
}

/// Result of upfront batch validation before any input is emitted.
#[derive(Debug)]
pub enum BatchValidationFailure {
    /// Envelope-level count violation (empty or > [`MAX_BATCH_STEPS`]).
    Envelope(String),
    /// Per-step structural violation: zero input emitted, failing item identified,
    /// all other items marked [`StepOutcome::Skipped`].
    StepInvalid(BatchReceipt),
}

/// Effective maximum flat steps per desktop batch, unified with `ActionBlock::MAX_STEPS` (128)
/// so E1 does not reject 65..=128 step batches admitted by CLI / DeviceRuntime (F1).
pub const EFFECTIVE_MAX_BATCH_STEPS: usize = if 128 > MAX_BATCH_STEPS {
    128
} else {
    MAX_BATCH_STEPS
};

#[cfg(feature = "byok")]
const _: () = assert!(EFFECTIVE_MAX_BATCH_STEPS == crate::control::ActionBlock::MAX_STEPS);

/// Parses and validates an entire flat [`CoreAction::Batch`] upfront.
///
/// Rejects empty batches, batches over [`EFFECTIVE_MAX_BATCH_STEPS`] (128), nested `Batch`,
/// embedded `Stop`, `Inspect` (requires fresh observation), and `Target::Query`.
pub fn validate_batch(
    steps: &[CoreAction],
    source_observation_id: u64,
    held: HeldInputs,
) -> Result<Vec<ValidatedBatchStep>, BatchValidationFailure> {
    if steps.is_empty() {
        return Err(BatchValidationFailure::Envelope(
            "Batch must contain at least 1 step".into(),
        ));
    }
    if steps.len() > EFFECTIVE_MAX_BATCH_STEPS {
        return Err(BatchValidationFailure::Envelope(format!(
            "Batch length {} exceeds maximum of {EFFECTIVE_MAX_BATCH_STEPS} steps",
            steps.len()
        )));
    }
    let mut validated = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let step_err = match step {
            CoreAction::Batch { .. } => Some(("nested_batch", "Nested Batch is not allowed".to_owned())),
            CoreAction::Stop => Some((
                "embedded_stop",
                "Stop cannot be embedded inside a Batch; send CoreIpcRequest::Stop on the control lane".to_owned(),
            )),
            CoreAction::Inspect { .. } => Some((
                "inspect_in_batch",
                "Inspect requires a new observation and must end the batch before inspecting".to_owned(),
            )),
            other => match core_action_to_primitive(other) {
                Ok(op) => {
                    validated.push(ValidatedBatchStep {
                        index,
                        action: other.clone(),
                        op,
                    });
                    None
                }
                Err(detail) => Some(("invalid_step", detail)),
            },
        };
        if let Some((code, detail)) = step_err {
            let mut items = Vec::with_capacity(steps.len());
            for j in 0..steps.len() {
                if j == index {
                    items.push(StepReceipt {
                        index: j,
                        outcome: StepOutcome::Failed,
                        receipt: None,
                        code: Some(code.to_owned()),
                        detail: Some(detail.clone()),
                    });
                } else {
                    items.push(StepReceipt {
                        index: j,
                        outcome: StepOutcome::Skipped,
                        receipt: None,
                        code: Some("batch_validation_failed".to_owned()),
                        detail: Some(format!("Skipped due to invalid step {index}")),
                    });
                }
            }
            return Err(BatchValidationFailure::StepInvalid(BatchReceipt {
                source_observation_id,
                items,
                cleanup: BatchCleanup::default(),
                held,
            }));
        }
    }
    Ok(validated)
}

/// Builds a dry-run [`BatchReceipt`] where every item is [`StepOutcome::Planned`].
pub fn planned_batch_receipt(
    source_observation_id: u64,
    step_count: usize,
    held: HeldInputs,
) -> BatchReceipt {
    let items = (0..step_count)
        .map(|index| StepReceipt {
            index,
            outcome: StepOutcome::Planned,
            receipt: None,
            code: None,
            detail: None,
        })
        .collect();
    BatchReceipt {
        source_observation_id,
        items,
        cleanup: BatchCleanup::default(),
        held,
    }
}

/// Receipt for a batch the local user did not approve. No step ran.
#[cfg(feature = "byok")]
pub fn refused_batch_receipt(
    source_observation_id: u64,
    step_count: usize,
    held: HeldInputs,
    code: &str,
    detail: &str,
) -> BatchReceipt {
    let mut receipt = planned_batch_receipt(source_observation_id, step_count, held);
    for (index, item) in receipt.items.iter_mut().enumerate() {
        item.outcome = if index == 0 { StepOutcome::Failed } else { StepOutcome::Skipped };
        item.code = Some(code.into());
        item.detail = Some(detail.into());
    }
    receipt
}

/// Returns `true` when this [`BatchReceipt`] represents a settled execution
/// (completed, partial, interrupted, applied_unverified, in_flight_unknown, or
/// planned) that must be persisted in the idempotency ledger so replays never
/// re-execute completed prefixes.
pub fn should_record_batch_idempotency(receipt: &BatchReceipt) -> bool {
    receipt.items.iter().any(|item| {
        matches!(
            item.outcome,
            StepOutcome::Executed
                | StepOutcome::AppliedUnverified
                | StepOutcome::InFlightUnknown
                | StepOutcome::Interrupted
                | StepOutcome::Planned
        )
    })
}

/// Per-step authorization/policy rejection surfaced before dispatching primitives.
#[derive(Clone, Debug)]
pub struct StepGuardError {
    pub outcome: StepOutcome,
    pub code: String,
    pub detail: String,
}

/// Shared execution parameters for [`execute_validated_batch`].
pub struct BatchExecParams {
    pub desktop: Arc<dyn DesktopBackend>,
    pub source_observation_id: u64,
    pub queued: Duration,
    pub pacing: ActionPacing,
    pub cursor_motion: crate::desktop::CursorMotionPolicy,
    pub cancel: CancellationToken,
    pub live_coexistence: Arc<Mutex<CoexistencePolicy>>,
    pub applied_prefix: Arc<AtomicUsize>,
    pub in_flight_applying: Arc<AtomicBool>,
}

/// Shared single-cursor batch executor used by both `CoreOwner` (Form A) and
/// `Owner` (Form B).
///
/// Guarantees:
/// - Fixed `source_observation_id` for the whole batch;
/// - Per-primitive cancellation, coexistence (`BackgroundStrict`), lease/epoch
///   (`check_authority`), and yield checks;
/// - Optional per-step pre-dispatch guard (`before_step`, e.g. Form B risk/focus check);
/// - Fail-fast tail truncation marking remaining steps `Skipped`;
/// - In-place reverse-order cleanup on interruption or mid-batch input failure;
/// - Accurate `BatchReceipt.held` readback from `desktop.held_inputs()`.
pub async fn execute_validated_batch<AuthFn, StepGuardFn, StepGuardFut>(
    params: BatchExecParams,
    steps: Vec<ValidatedBatchStep>,
    mut check_authority: AuthFn,
    mut before_step: StepGuardFn,
) -> BatchReceipt
where
    AuthFn: FnMut() -> Result<(), (StepOutcome, String, String)>,
    StepGuardFn: FnMut(&ValidatedBatchStep) -> StepGuardFut,
    StepGuardFut: Future<Output = Result<(), StepGuardError>>,
{
    let total = steps.len();
    let mut items = Vec::with_capacity(total);
    let mut cleanup = BatchCleanup::default();
    let mut any_input_dispatched = false;
    let mut truncated_reason: Option<(String, String)> = None;

    for step in steps {
        if let Some((ref code, ref detail)) = truncated_reason {
            items.push(StepReceipt {
                index: step.index,
                outcome: StepOutcome::Skipped,
                receipt: None,
                code: Some(code.clone()),
                detail: Some(detail.clone()),
            });
            continue;
        }

        if let Err((outcome, code, detail)) = check_authority() {
            items.push(StepReceipt {
                index: step.index,
                outcome,
                receipt: None,
                code: Some(code.clone()),
                detail: Some(detail.clone()),
            });
            if any_input_dispatched {
                cleanup = run_batch_cleanup(&params.desktop).await;
            }
            truncated_reason = Some((
                if outcome == StepOutcome::Interrupted {
                    "batch_interrupted".into()
                } else {
                    "batch_aborted".into()
                },
                format!("Skipped after step {} ({code})", step.index),
            ));
            continue;
        }

        if let Err(guard_err) = before_step(&step).await {
            items.push(StepReceipt {
                index: step.index,
                outcome: guard_err.outcome,
                receipt: None,
                code: Some(guard_err.code.clone()),
                detail: Some(guard_err.detail.clone()),
            });
            if any_input_dispatched && guard_err.outcome == StepOutcome::Interrupted {
                cleanup = run_batch_cleanup(&params.desktop).await;
            }
            truncated_reason = Some((
                "batch_aborted".into(),
                format!("Skipped after step {} ({})", step.index, guard_err.code),
            ));
            continue;
        }

        let step_started = Instant::now();
        let queued_ms = if step.index == 0 {
            u64::try_from(params.queued.as_millis()).unwrap_or(u64::MAX)
        } else {
            0
        };

        let step_result: Result<ExecutionReceipt, (StepOutcome, String, String, bool)> = match step.op {
            ResolvedCoreOp::Wait(dur) => {
                if dur.is_zero() {
                    if params.cancel.is_cancelled() {
                        Err((
                            StepOutcome::Interrupted,
                            "cancelled".into(),
                            "Batch wait interrupted by cancellation or stop".into(),
                            true,
                        ))
                    } else {
                        tokio::task::yield_now().await;
                        if params.cancel.is_cancelled() {
                            Err((
                                StepOutcome::Interrupted,
                                "cancelled".into(),
                                "Batch wait interrupted by cancellation or stop".into(),
                                true,
                            ))
                        } else {
                            match check_authority() {
                                Ok(()) => Ok(ExecutionReceipt {
                                    observation_id: params.source_observation_id,
                                    queued_ms,
                                    grounding_ms: None,
                                    execution_ms: u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                                }),
                                Err((outcome, code, detail)) => Err((outcome, code, detail, true)),
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = params.cancel.cancelled() => Err((
                            StepOutcome::Interrupted,
                            "cancelled".into(),
                            "Batch wait interrupted by cancellation or stop".into(),
                            true,
                        )),
                        _ = tokio::time::sleep(dur) => match check_authority() {
                            Ok(()) => Ok(ExecutionReceipt {
                                observation_id: params.source_observation_id,
                                queued_ms,
                                grounding_ms: None,
                                execution_ms: u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                            }),
                            Err((outcome, code, detail)) => Err((outcome, code, detail, true)),
                        }
                    }
                }
            }
            ResolvedCoreOp::ReleaseAll => {
                match params.desktop.release_all_inputs().await {
                    Ok(()) => Ok(ExecutionReceipt {
                        observation_id: params.source_observation_id,
                        queued_ms,
                        grounding_ms: None,
                        execution_ms: u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    }),
                    Err(err) => Err(classify_desktop_error(err, false)),
                }
            }
            ResolvedCoreOp::Primitives(prims) => {
                let mut prim_err = None;
                let mut prims_done_in_step = 0usize;
                for prim in prims {
                    tokio::task::yield_now().await;
                    let policy = *params.live_coexistence.lock().unwrap_or_else(|e| e.into_inner());
                    if policy.is_background_strict() && !params.desktop.supports_background_input() {
                        prim_err = Some((
                            StepOutcome::Failed,
                            "background_strict_denied".into(),
                            "Background-strict mode denies shared foreground input".into(),
                            prims_done_in_step > 0 || any_input_dispatched,
                        ));
                        break;
                    }
                    if let Err((outcome, code, detail)) = check_authority() {
                        prim_err = Some((outcome, code, detail, prims_done_in_step > 0 || any_input_dispatched));
                        break;
                    }
                    // P2 streamed-stroke timing: reuse the existing `DesktopBackend::with_sample_timing`
                    // seam ONLY when E1's authoritative held-input ledger confirms a mouse button
                    // is already held down. Ordinary single-point moves and explicit Drag actions
                    // keep smooth easing, while held-drag moves track directly without adding any
                    // unconditional sleep to public E1 batches.
                    let held_stream_move = matches!(prim, Primitive::Move { .. })
                        && !params.desktop.held_inputs().buttons.is_empty();
                    params.in_flight_applying.store(true, Ordering::Release);
                    let apply_fut = params.desktop.apply_paced(
                        params.source_observation_id,
                        prim,
                        params.pacing,
                        params.cancel.clone(),
                    );
                    let apply_res = if held_stream_move {
                        <dyn DesktopBackend>::with_sample_timing(apply_fut).await
                    } else {
                        <dyn DesktopBackend>::with_cursor_motion(params.cursor_motion, apply_fut)
                            .await
                    };
                    params.in_flight_applying.store(false, Ordering::Release);
                    match apply_res {
                        Ok(_) => {
                            params.applied_prefix.fetch_add(1, Ordering::Release);
                            prims_done_in_step += 1;
                            any_input_dispatched = true;
                        }
                        Err(err) => {
                            prim_err = Some(classify_desktop_error(
                                err,
                                prims_done_in_step > 0 || any_input_dispatched,
                            ));
                            break;
                        }
                    }
                }
                match prim_err {
                    None => Ok(ExecutionReceipt {
                        observation_id: params.source_observation_id,
                        queued_ms,
                        grounding_ms: None,
                        execution_ms: u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    }),
                    Some(err) => Err(err),
                }
            }
            ResolvedCoreOp::Inspect => Err((
                StepOutcome::Failed,
                "inspect_in_batch".into(),
                "Inspect is not permitted inside a batch".into(),
                false,
            )),
        };

        match step_result {
            Ok(receipt) => items.push(StepReceipt {
                index: step.index,
                outcome: StepOutcome::Executed,
                receipt: Some(receipt),
                code: None,
                detail: None,
            }),
            Err((outcome, code, detail, needs_cleanup)) => {
                items.push(StepReceipt {
                    index: step.index,
                    outcome,
                    receipt: None,
                    code: Some(code.clone()),
                    detail: Some(detail.clone()),
                });
                if needs_cleanup {
                    cleanup = run_batch_cleanup(&params.desktop).await;
                }
                truncated_reason = Some((
                    if outcome == StepOutcome::Interrupted {
                        "batch_interrupted".into()
                    } else {
                        "batch_aborted".into()
                    },
                    format!("Skipped after step {} ({code})", step.index),
                ));
            }
        }
    }

    if truncated_reason.is_some()
        && (!params.desktop.held_inputs().buttons.is_empty()
            || !params.desktop.held_inputs().keys.is_empty())
        && !cleanup.confirmed
    {
        cleanup = run_batch_cleanup(&params.desktop).await;
    }
    let held = params.desktop.held_inputs();
    BatchReceipt {
        source_observation_id: params.source_observation_id,
        items,
        cleanup,
        held,
    }
}

fn classify_desktop_error(error: DesktopError, needs_cleanup: bool) -> (StepOutcome, String, String, bool) {
    match error {
        DesktopError::Cancelled => (
            StepOutcome::Interrupted,
            "cancelled".into(),
            "Desktop operation cancelled".into(),
            true,
        ),
        DesktopError::StaleObservation(id) => (
            StepOutcome::Failed,
            "stale_observation".into(),
            format!("Observation {id} no longer matches the display geometry"),
            needs_cleanup,
        ),
        DesktopError::InvalidInput(msg) => (
            StepOutcome::Failed,
            "invalid_input".into(),
            msg,
            needs_cleanup,
        ),
        DesktopError::Unavailable(msg) => (
            StepOutcome::Failed,
            "desktop_unavailable".into(),
            msg,
            needs_cleanup,
        ),
        DesktopError::Backend(msg) => (
            StepOutcome::Failed,
            "backend_error".into(),
            msg,
            true,
        ),
    }
}

async fn run_batch_cleanup(desktop: &Arc<dyn DesktopBackend>) -> BatchCleanup {
    match tokio::time::timeout(
        crate::control::idempotency::STOP_CLEANUP_WAIT,
        desktop.release_all_inputs(),
    )
    .await
    {
        Ok(Ok(())) => BatchCleanup {
            attempted: true,
            confirmed: true,
            error: None,
        },
        Ok(Err(err)) => BatchCleanup {
            attempted: true,
            confirmed: false,
            error: Some(err.to_string()),
        },
        Err(_) => BatchCleanup {
            attempted: true,
            confirmed: false,
            error: Some("Timed out waiting for held input release confirmation".into()),
        },
    }
}

/// Errors returned while deriving or building a wire [`WireObservationMeta`] view.
#[derive(Debug, thiserror::Error)]
pub enum ViewBuildError {
    #[error("Source observation {0} was evicted from the 16-slot frame pool; re-observe")]
    Evicted(u64),
    #[error("Source observation {0} is unknown or outside the active session; re-observe")]
    StaleOrUnknown(u64),
    #[error("Invalid view request: {0}")]
    Invalid(String),
    #[error("View encoding failed: {0}")]
    Encode(String),
}

/// Builds a same-frame derived view from a retained slot in `desktop.source_frame_pool()`,
pub(crate) fn effective_a11y_config_for_request(
    req: &ObserveViewRequest,
) -> cua_contract::EffectiveA11yConfig {
    let defaults = cua_contract::EffectiveA11yConfig::default();
    cua_contract::EffectiveA11yConfig {
        max_depth: req.max_accessibility_depth.unwrap_or(defaults.max_depth),
        max_nodes: req.max_accessibility_nodes.unwrap_or(defaults.max_nodes),
        text_cap_chars: req
            .accessibility_text_cap_chars
            .unwrap_or(defaults.text_cap_chars),
        timeout_ms: req.accessibility_timeout_ms.unwrap_or(defaults.timeout_ms),
    }
}

/// without capturing a new desktop frame or advancing `status.observation_id`.
#[allow(clippy::too_many_arguments)]
pub async fn build_derived_observation_view(
    desktop: &Arc<dyn DesktopBackend>,
    req: &ObserveViewRequest,
    source_id: u64,
    session_id: String,
    generation_id: u64,
    execution_epoch: ExecutionEpoch,
    fallback_scene_revision: u64,
) -> Result<(WireObservationMeta, Vec<u8>), ViewBuildError> {
    let Some(pool) = desktop.source_frame_pool() else {
        return Err(ViewBuildError::StaleOrUnknown(source_id));
    };
    let slot = match pool.get(source_id) {
        Ok(slot) => slot,
        Err(SourceFrameError::Evicted { observation_id }) => {
            return Err(ViewBuildError::Evicted(observation_id));
        }
        Err(SourceFrameError::UnknownObservation(id)) => {
            return Err(ViewBuildError::StaleOrUnknown(id));
        }
        Err(err) => return Err(ViewBuildError::Invalid(err.to_string())),
    };

    let roi = req.roi.unwrap_or(slot.bounds);
    let max_size = req.capture.max_size;
    let format = req.format;
    let quality = req.quality;
    let resize_filter = req.resize_filter.unwrap_or_default();
    let jpeg_subsampling = req.jpeg_subsampling.unwrap_or_default();
    let png_compression = req.png_compression.unwrap_or_default();
    let png_filter = req.png_filter.unwrap_or_default();
    let active_window_id = slot.active_window.as_ref().map(|w| w.id.clone());

    let include_ax = req.include_accessibility;
    let a11y_config = effective_a11y_config_for_request(req);
    let snapshot_scope = Some((
        session_id.clone(),
        generation_id,
        execution_epoch,
        Some(slot.observation_id),
    ));
    let ax_fut = async {
        if include_ax {
            Some(
                accessibility_summary_with_scope(
                    desktop,
                    active_window_id.as_deref(),
                    a11y_config,
                    snapshot_scope,
                )
                .await,
            )
        } else {
            None
        }
    };

    let slot_frame = Arc::clone(&slot.frame);
    let slot_bounds = slot.bounds;
    let known_opaque = desktop.captures_opaque_frames();
    let encode_fut = tokio::task::spawn_blocking(move || {
        let (raster, resolved_roi) = crate::frame::render_view_raster_cow_with_filter(
            slot_frame.as_ref(),
            slot_bounds,
            Some(roi),
            max_size,
            resize_filter,
            known_opaque,
        )
        .map_err(|e| ViewBuildError::Invalid(e.to_string()))?;
        let dims = raster.dimensions();
        let pixel_hash = (format == cua_contract::ImageFormat::Png).then(|| crate::frame::sampled_pixel_hash(&raster));
        let bytes = crate::frame::encode_image_view_with_options(
            &raster,
            format,
            quality,
            jpeg_subsampling,
            png_compression,
            png_filter,
        )
        .map_err(ViewBuildError::Encode)?;
        Ok::<_, ViewBuildError>((bytes, dims, resolved_roi, pixel_hash))
    });

    let (accessibility, encode_res) = tokio::join!(ax_fut, encode_fut);
    let (image_bytes, delivered_size, resolved_roi, sampled_pixel_hash) = encode_res
        .map_err(|e| ViewBuildError::Encode(format!("view encode task aborted: {e}")))??;

    let scene_revision = if slot.scene_revision != 0 {
        slot.scene_revision
    } else {
        fallback_scene_revision
    };
    let mut meta = build_wire_observation_meta(
        slot.observation_id,
        session_id,
        generation_id,
        execution_epoch,
        scene_revision,
        req.capture.monitor_id.clone(),
        slot.bounds,
        slot.frame.dimensions(),
        resolved_roi,
        delivered_size,
        format,
        slot.monitors,
        slot.active_window,
        None,
        Some(slot.source_digest),
        true,
        true,
        accessibility,
    );
    meta.sampled_pixel_hash = sampled_pixel_hash;
    Ok((meta, image_bytes))
}

/// Builds a fresh view from an already-captured [`Observation`], preferring its
/// native-resolution pool slot for ROI cropping so JPEG downscaling is never magnified.
#[allow(clippy::too_many_arguments)]
pub async fn build_fresh_observation_view(
    desktop: &Arc<dyn DesktopBackend>,
    obs: Observation,
    req: &ObserveViewRequest,
    session_id: String,
    generation_id: u64,
    execution_epoch: ExecutionEpoch,
    scene_revision: u64,
) -> Result<(WireObservationMeta, Vec<u8>), ViewBuildError> {
    build_fresh_observation_view_with_prefetched_ax(
        desktop,
        obs,
        req,
        session_id,
        generation_id,
        execution_epoch,
        scene_revision,
        None,
    )
    .await
}

/// Same as [`build_fresh_observation_view`], reusing a concurrently prefetched
/// accessibility summary only when it binds the exact same active window handle
/// as the captured observation (never substituting a stale focus target).
#[allow(clippy::too_many_arguments)]
pub async fn build_fresh_observation_view_with_prefetched_ax(
    desktop: &Arc<dyn DesktopBackend>,
    obs: Observation,
    req: &ObserveViewRequest,
    session_id: String,
    generation_id: u64,
    execution_epoch: ExecutionEpoch,
    scene_revision: u64,
    prefetched_ax: Option<cua_contract::AxSummary>,
) -> Result<(WireObservationMeta, Vec<u8>), ViewBuildError> {
    let pool_slot = desktop.source_frame_pool().and_then(|pool| {
        let _ = pool.set_scene_revision(obs.observation_id, scene_revision);
        pool.get(obs.observation_id).ok()
    });
    let same_frame_zoom_available = pool_slot.is_some();
    let source_digest = pool_slot.as_ref().map(|slot| slot.source_digest);
    let source_frame = pool_slot
        .as_ref()
        .map(|slot| Arc::clone(&slot.frame))
        .unwrap_or_else(|| Arc::clone(&obs.frame));
    let source_raster_size = source_frame.dimensions();

    let active_window_id = obs.active_window.as_ref().map(|w| w.id.clone());
    let include_ax = req.include_accessibility;
    let a11y_config = effective_a11y_config_for_request(req);
    let matched_prefetched_ax = prefetched_ax.filter(|ax| {
        ax.status != cua_contract::AxStatus::WindowChanged
            && same_window_id(ax.window_id.as_deref(), active_window_id.as_deref())
    });
    let snapshot_scope = Some((
        session_id.clone(),
        generation_id,
        execution_epoch,
        Some(obs.observation_id),
    ));
    let ax_fut = async {
        if !include_ax {
            None
        } else if let Some(ax) = matched_prefetched_ax {
            Some(ax)
        } else {
            Some(
                accessibility_summary_with_scope(
                    desktop,
                    active_window_id.as_deref(),
                    a11y_config,
                    snapshot_scope,
                )
                .await,
            )
        }
    };

    let obs_bounds = obs.bounds;
    let roi = req.roi;
    let max_size = req.capture.max_size;
    let format = req.format;
    let quality = req.quality;
    let resize_filter = req.resize_filter.unwrap_or_default();
    let jpeg_subsampling = req.jpeg_subsampling.unwrap_or_default();
    let png_compression = req.png_compression.unwrap_or_default();
    let png_filter = req.png_filter.unwrap_or_default();
    let known_opaque = desktop.captures_opaque_frames();
    let encode_fut = tokio::task::spawn_blocking(move || {
        let (raster, resolved_roi) = crate::frame::render_view_raster_cow_with_filter(
            source_frame.as_ref(),
            obs_bounds,
            roi,
            max_size,
            resize_filter,
            known_opaque,
        )
        .map_err(|e| ViewBuildError::Invalid(e.to_string()))?;
        let dims = raster.dimensions();
        let pixel_hash = (format == cua_contract::ImageFormat::Png).then(|| crate::frame::sampled_pixel_hash(&raster));
        let bytes = crate::frame::encode_image_view_with_options(
            &raster,
            format,
            quality,
            jpeg_subsampling,
            png_compression,
            png_filter,
        )
        .map_err(ViewBuildError::Encode)?;
        Ok::<_, ViewBuildError>((bytes, dims, resolved_roi, pixel_hash))
    });

    let (accessibility, encode_res) = tokio::join!(ax_fut, encode_fut);
    let (image_bytes, delivered_size, resolved_roi, sampled_pixel_hash) = encode_res
        .map_err(|e| ViewBuildError::Encode(format!("view encode task aborted: {e}")))??;

    let mut meta = build_wire_observation_meta(
        obs.observation_id,
        session_id,
        generation_id,
        execution_epoch,
        scene_revision,
        req.capture.monitor_id.clone(),
        obs.bounds,
        source_raster_size,
        resolved_roi,
        delivered_size,
        format,
        obs.monitors,
        obs.active_window,
        obs.pointer,
        source_digest,
        same_frame_zoom_available,
        false,
        accessibility,
    );
    meta.sampled_pixel_hash = sampled_pixel_hash;
    Ok((meta, image_bytes))
}

/// Builds a passive read-only observation view from a [`crate::desktop::PassiveRoiCapture`].
///
/// Preserves the full display/desktop `source_bounds` for coordinate mapping,
/// encodes directly from the physically cropped ROI buffer without full-screen
/// BitBlt or `SharedSourceFramePool` registration, and explicitly reports
/// `same_frame_zoom_available = false` and `source_digest = None`.
#[allow(clippy::too_many_arguments)]
pub async fn build_passive_roi_observation_view_with_prefetched_ax(
    desktop: &Arc<dyn DesktopBackend>,
    capture: crate::desktop::PassiveRoiCapture,
    req: &ObserveViewRequest,
    session_id: String,
    generation_id: u64,
    execution_epoch: ExecutionEpoch,
    scene_revision: u64,
    prefetched_ax: Option<cua_contract::AxSummary>,
) -> Result<(WireObservationMeta, Vec<u8>), ViewBuildError> {
    let obs = capture.observation;
    let captured_roi = capture.captured_roi;
    let active_window_id = obs.active_window.as_ref().map(|w| w.id.clone());
    let include_ax = req.include_accessibility;
    let a11y_config = effective_a11y_config_for_request(req);
    let matched_prefetched_ax = prefetched_ax.filter(|ax| {
        ax.status != cua_contract::AxStatus::WindowChanged
            && same_window_id(ax.window_id.as_deref(), active_window_id.as_deref())
    });
    let snapshot_scope = Some((
        session_id.clone(),
        generation_id,
        execution_epoch,
        Some(obs.observation_id),
    ));
    let ax_fut = async {
        if !include_ax {
            None
        } else if let Some(ax) = matched_prefetched_ax {
            Some(ax)
        } else {
            Some(
                accessibility_summary_with_scope(
                    desktop,
                    active_window_id.as_deref(),
                    a11y_config,
                    snapshot_scope,
                )
                .await,
            )
        }
    };

    let source_frame = Arc::clone(&obs.frame);
    let roi = req.roi.unwrap_or(captured_roi);
    let max_size = req.capture.max_size;
    let format = req.format;
    let quality = req.quality;
    let resize_filter = req.resize_filter.unwrap_or_default();
    let jpeg_subsampling = req.jpeg_subsampling.unwrap_or_default();
    let png_compression = req.png_compression.unwrap_or_default();
    let png_filter = req.png_filter.unwrap_or_default();
    let known_opaque = desktop.captures_opaque_frames();
    let encode_fut = tokio::task::spawn_blocking(move || {
        let (raster, resolved_roi) = crate::frame::render_view_raster_cow_with_filter(
            source_frame.as_ref(),
            captured_roi,
            Some(roi),
            max_size,
            resize_filter,
            known_opaque,
        )
        .map_err(|e| ViewBuildError::Invalid(e.to_string()))?;
        let dims = raster.dimensions();
        let pixel_hash = (format == cua_contract::ImageFormat::Png)
            .then(|| crate::frame::sampled_pixel_hash(&raster));
        let bytes = crate::frame::encode_image_view_with_options(
            &raster,
            format,
            quality,
            jpeg_subsampling,
            png_compression,
            png_filter,
        )
        .map_err(ViewBuildError::Encode)?;
        Ok::<_, ViewBuildError>((bytes, dims, resolved_roi, pixel_hash))
    });

    let (accessibility, encode_res) = tokio::join!(ax_fut, encode_fut);
    let (image_bytes, delivered_size, resolved_roi, sampled_pixel_hash) = encode_res
        .map_err(|e| ViewBuildError::Encode(format!("view encode task aborted: {e}")))??;

    let mut meta = build_wire_observation_meta(
        obs.observation_id,
        session_id,
        generation_id,
        execution_epoch,
        scene_revision,
        req.capture.monitor_id.clone(),
        obs.bounds,
        (obs.bounds.width, obs.bounds.height),
        resolved_roi,
        delivered_size,
        format,
        obs.monitors,
        obs.active_window,
        obs.pointer,
        None,
        false,
        false,
        accessibility,
    );
    meta.sampled_pixel_hash = sampled_pixel_hash;
    Ok((meta, image_bytes))
}

/// Compares two OS window IDs, treating hex pointer formatting (`0x0000000000010204`)
/// and canonical hex formatting (`0x10204`) as the same handle.
fn same_window_id(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(left), Some(right)) = (a, b) else {
        return false;
    };
    if left == right {
        return true;
    }
    let parse_hex = |s: &str| {
        s.trim()
            .strip_prefix("0x")
            .or_else(|| s.trim().strip_prefix("0X"))
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
    };
    matches!((parse_hex(left), parse_hex(right)), (Some(l), Some(r)) if l == r)
}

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

// ============================================================================
// Form B DesktopDirect execution (63a §1.4 / §1.5 / §3.2 / §3.3)
// ============================================================================
#[cfg(feature = "byok")]
mod direct {
    use std::sync::Arc;
    use std::time::Duration;

    use cua_contract::{
        CursorCompositionMode, DesktopDirect, DesktopDirectCapabilities, DesktopDirectOutcome,
        DesktopDirectResponse, DirectActionError, DirectEvidenceItem, DirectWindowInfo,
        ExecutionEpoch, MonitorInfo, ObservationMeta as WireObservationMeta, ObserveViewRequest,
        PointerState, Rect, SettleOutcome, WindowInfo,
    };
    use tokio_util::sync::CancellationToken;

    use crate::desktop::{CaptureRequest, DesktopBackend, DesktopError, Observation};
    use crate::frame::{
        FrameSignature, RoiComparison, build_wire_observation_meta, compare_roi_pixels,
        frame_signature_luma_mad,
    };

    use super::{ViewBuildError, effective_a11y_config_for_request};

    /// Which execution host serves `DesktopDirect`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum DesktopDirectHostMode {
        /// Windows uses the native Win32 host; other platforms fall back to the trait backend.
        #[default]
        Auto,
        /// Force the native host when supported, otherwise behave like the trait backend.
        Platform,
        /// Force the `DesktopBackend` trait host (used for deterministic tests / fake desktops).
        Backend,
    }

    /// Cloneable direct-action host stored on `ControlHandle` and `Owner`.
    #[derive(Clone)]
    pub struct DirectHost {
        mode: DesktopDirectHostMode,
        platform: bool,
        desktop: Arc<dyn DesktopBackend>,
    }

    impl DirectHost {
        pub fn new(mode: DesktopDirectHostMode, desktop: Arc<dyn DesktopBackend>) -> Self {
            let platform = match mode {
                DesktopDirectHostMode::Auto | DesktopDirectHostMode::Platform => {
                    cfg!(target_os = "windows")
                        && desktop.capabilities().intervention.is_some_and(|intervention| {
                            intervention.source == cua_contract::InterventionSource::Win32LowLevelHook
                        })
                }
                DesktopDirectHostMode::Backend => false,
            };
            Self {
                mode,
                platform,
                desktop,
            }
        }

        pub fn mode(&self) -> DesktopDirectHostMode {
            self.mode
        }

        pub fn is_platform(&self) -> bool {
            self.platform
        }

        pub fn desktop(&self) -> Arc<dyn DesktopBackend> {
            Arc::clone(&self.desktop)
        }

        /// Honest runtime capability report for the active host.
        pub fn capabilities(&self) -> DesktopDirectCapabilities {
            if self.platform {
                DesktopDirectCapabilities {
                    launch_app: true,
                    open_url: true,
                    list_windows: true,
                    focus_window: true,
                    set_window_state: true,
                    set_window_bounds: true,
                    ui_press: true,
                    ui_set: true,
                    ui_focus: true,
                    cursor_composition: true,
                    adaptive_settle: true,
                }
            } else {
                DesktopDirectCapabilities {
                    launch_app: false,
                    open_url: false,
                    list_windows: true,
                    focus_window: true,
                    set_window_state: false,
                    set_window_bounds: false,
                    ui_press: false,
                    ui_set: false,
                    ui_focus: false,
                    cursor_composition: false,
                    adaptive_settle: true,
                }
            }
        }
    }

    /// Session identity and execution mode captured when a direct job is admitted.
    #[derive(Clone, Debug)]
    pub struct DirectContext {
        pub session_id: String,
        pub generation_id: u64,
        pub execution_epoch: ExecutionEpoch,
        pub scene_revision: u64,
        pub execution_mode: crate::control::ExecutionMode,
        pub valid_observation_id: Option<u64>,
    }

    /// Returns true when the direct request mutates desktop state.
    pub fn direct_is_mutating(request: &DesktopDirect) -> bool {
        matches!(
            request,
            DesktopDirect::LaunchApp { .. }
                | DesktopDirect::OpenUrl { .. }
                | DesktopDirect::FocusWindow { .. }
                | DesktopDirect::SetWindowState { .. }
                | DesktopDirect::SetWindowBounds { .. }
                | DesktopDirect::Press { .. }
                | DesktopDirect::Set { .. }
                | DesktopDirect::Focus { .. }
        )
    }

    fn direct_route(request: &DesktopDirect) -> &'static str {
        match request {
            DesktopDirect::LaunchApp { .. } | DesktopDirect::OpenUrl { .. } => "shell",
            DesktopDirect::ListWindows { .. }
            | DesktopDirect::FocusWindow { .. }
            | DesktopDirect::SetWindowState { .. }
            | DesktopDirect::SetWindowBounds { .. } => "window",
            DesktopDirect::Press { .. }
            | DesktopDirect::Set { .. }
            | DesktopDirect::Focus { .. } => "accessibility",
            DesktopDirect::ObserveView { .. } | DesktopDirect::WaitSettle { .. } => "none",
        }
    }

    fn outcome_base(route: &str, state: &str, executed: u32, effect: &str) -> DesktopDirectOutcome {
        DesktopDirectOutcome {
            ok: false,
            route: route.into(),
            state: state.into(),
            executed,
            effect: effect.into(),
            settle: SettleOutcome::NotApplicable,
            ..Default::default()
        }
    }

    fn direct_error(
        route: &str,
        code: &str,
        hint: impl Into<String>,
        field: Option<&str>,
        candidates: Vec<String>,
    ) -> DesktopDirectOutcome {
        let mut outcome = outcome_base(route, "not_executed", 0, "refused");
        outcome.error = Some(DirectActionError {
            code: code.into(),
            hint: hint.into(),
            field: field.map(str::to_owned),
            failed_index: None,
            candidates,
        });
        outcome
    }

    fn evidence(kind: &str, detail: impl Into<String>) -> DirectEvidenceItem {
        DirectEvidenceItem {
            kind: kind.into(),
            detail: detail.into(),
        }
    }

    fn dry_run_outcome(route: &str) -> DesktopDirectOutcome {
        let mut outcome = outcome_base(route, "planned", 0, "unverifiable");
        outcome.ok = true;
        outcome.evidence.push(evidence(
            "dry_run",
            "ExecutionMode::DryRun planned the request without dispatching host input",
        ));
        outcome
    }

    fn guide_refused_outcome(route: &str) -> DesktopDirectOutcome {
        let mut outcome = outcome_base(route, "not_executed", 0, "refused");
        outcome.error = Some(DirectActionError {
            code: "guide_mode".into(),
            hint: "Desktop input is disabled in Guide mode".into(),
            field: None,
            failed_index: None,
            candidates: Vec::new(),
        });
        outcome
    }

    fn step_confirm_refused_outcome(route: &str) -> DesktopDirectOutcome {
        direct_error(
            route,
            "confirmation_required",
            "StepConfirm requires interactive confirmation before executing this direct action",
            None,
            Vec::new(),
        )
    }

    /// Refusal outcome for a direct request rejected by the interactive review
    /// gate (unavailable overlay, cancellation, expiry, or revoked authority).
    pub fn direct_review_refused_outcome(
        request: &DesktopDirect,
        code: &str,
        hint: impl Into<String>,
    ) -> DesktopDirectOutcome {
        direct_error(direct_route(request), code, hint, None, Vec::new())
    }

    /// Review card content for a mutating direct request; never exposes raw
    /// typed values (only character counts for `Set`).
    pub fn direct_review_details(
        request: &DesktopDirect,
    ) -> std::sync::Arc<crate::overlay::ReviewDetails> {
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
                use cua_contract::WindowStateAction;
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

    fn interrupted_outcome(route: &str, executed: u32) -> DesktopDirectOutcome {
        let mut outcome = outcome_base(route, "interrupted", executed, "unverifiable");
        outcome.error = Some(DirectActionError {
            code: "cancelled".into(),
            hint: "已停止。".into(),
            field: None,
            failed_index: None,
            candidates: Vec::new(),
        });
        outcome.hint = Some("已停止。".into());
        outcome
    }

    fn unsupported_backend_outcome(route: &str, operation: &str) -> DesktopDirectOutcome {
        direct_error(
            route,
            "desktop_unavailable",
            format!(
                "{operation} is unavailable on the trait backend host; use the native Win32 host"
            ),
            None,
            Vec::new(),
        )
    }

    fn view_error_to_control(err: ViewBuildError) -> super::super::ControlError {
        match err {
            ViewBuildError::Evicted(_) | ViewBuildError::StaleOrUnknown(_) => {
                super::super::ControlError::StaleBinding(err.to_string())
            }
            ViewBuildError::Invalid(msg) => super::super::ControlError::InvalidRequest(msg),
            ViewBuildError::Encode(msg) => {
                super::super::ControlError::Desktop(DesktopError::Backend(msg))
            }
        }
    }

    // ------------------------------------------------------------------------
    // Cursor overlay + cursor-composited observation view
    // ------------------------------------------------------------------------

    #[derive(Clone, Debug, Default)]
    pub struct CursorSpriteData {
        pub width: u32,
        pub height: u32,
        pub hotspot_x: i32,
        pub hotspot_y: i32,
        pub rgba: Vec<u8>,
    }

    #[derive(Clone, Debug, Default)]
    pub struct CursorOverlay {
        pub visible: bool,
        pub x: i32,
        pub y: i32,
        pub kind: String,
        pub sprite: Option<CursorSpriteData>,
    }

    impl CursorOverlay {
        pub fn hidden() -> Self {
            Self::default()
        }
    }

    fn cursor_overlay_for_host(platform: bool) -> CursorOverlay {
        if platform {
            capture_cursor_overlay()
        } else {
            CursorOverlay::hidden()
        }
    }

    #[cfg(target_os = "windows")]
    fn capture_cursor_overlay() -> CursorOverlay {
        let snap = crate::desktop::win32::gdi::capture_cursor_snapshot();
        CursorOverlay {
            visible: snap.visible,
            x: snap.x,
            y: snap.y,
            kind: snap.kind,
            sprite: snap.sprite.map(|s| CursorSpriteData {
                width: s.width,
                height: s.height,
                hotspot_x: s.hotspot_x,
                hotspot_y: s.hotspot_y,
                rgba: s.rgba,
            }),
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn capture_cursor_overlay() -> CursorOverlay {
        CursorOverlay::hidden()
    }

    #[cfg(target_os = "windows")]
    fn composite_overlay(
        image: &mut image::RgbaImage,
        roi: Rect,
        cursor: &CursorOverlay,
        mode: CursorCompositionMode,
    ) {
        let snapshot = crate::desktop::win32::gdi::CursorSnapshot {
            visible: cursor.visible,
            x: cursor.x,
            y: cursor.y,
            kind: cursor.kind.clone(),
            sprite: cursor.sprite.as_ref().map(|s| {
                crate::desktop::win32::gdi::CursorSprite {
                    width: s.width,
                    height: s.height,
                    hotspot_x: s.hotspot_x,
                    hotspot_y: s.hotspot_y,
                    rgba: s.rgba.clone(),
                }
            }),
        };
        crate::desktop::win32::gdi::composite_cursor_rgba(image, roi, &snapshot, mode);
    }

    #[cfg(not(target_os = "windows"))]
    fn composite_overlay(
        _image: &mut image::RgbaImage,
        _roi: Rect,
        _cursor: &CursorOverlay,
        _mode: CursorCompositionMode,
    ) {
    }

    fn point_in_rect(rect: Rect, x: i32, y: i32) -> bool {
        let px = i64::from(x);
        let py = i64::from(y);
        px >= i64::from(rect.x)
            && py >= i64::from(rect.y)
            && px < i64::from(rect.x) + i64::from(rect.width)
            && py < i64::from(rect.y) + i64::from(rect.height)
    }

    /// Output of a cursor-composited observation view.
    #[derive(Clone, Debug)]
    pub struct CursorObservationView {
        pub meta: WireObservationMeta,
        pub image: Vec<u8>,
        pub cursor_kind: Option<String>,
        pub pointer_visible: bool,
        pub(crate) source_observation: Option<Observation>,
    }

    struct CursorViewSource {
        observation_id: u64,
        source_frame: Arc<image::RgbaImage>,
        source_bounds: Rect,
        source_raster_size: (u32, u32),
        monitors: Vec<MonitorInfo>,
        active_window: Option<WindowInfo>,
        pointer: Option<PointerState>,
        source_digest: Option<u128>,
        same_frame_zoom_available: bool,
        derived_from_source: bool,
        scene_revision: u64,
    }

    #[allow(clippy::too_many_arguments)]
    async fn render_cursor_view(
        desktop: &Arc<dyn DesktopBackend>,
        source: CursorViewSource,
        req: &ObserveViewRequest,
        cursor_mode: CursorCompositionMode,
        cursor: CursorOverlay,
        session_id: String,
        generation_id: u64,
        execution_epoch: ExecutionEpoch,
        prefetched_ax: Option<cua_contract::AxSummary>,
    ) -> Result<CursorObservationView, ViewBuildError> {
        let active_window_id = source.active_window.as_ref().map(|w| w.id.clone());
        let include_ax = req.include_accessibility;
        let a11y_config = effective_a11y_config_for_request(req);
        let matched_prefetched_ax = prefetched_ax.filter(|ax| {
            ax.status != cua_contract::AxStatus::WindowChanged
                && super::same_window_id(ax.window_id.as_deref(), active_window_id.as_deref())
        });
        let snapshot_scope = Some((
            session_id.clone(),
            generation_id,
            execution_epoch,
            Some(source.observation_id),
        ));
        let ax_fut = async {
            if !include_ax {
                None
            } else if let Some(ax) = matched_prefetched_ax {
                Some(ax)
            } else {
                Some(
                    super::accessibility_summary_with_scope(
                        desktop,
                        active_window_id.as_deref(),
                        a11y_config,
                        snapshot_scope,
                    )
                    .await,
                )
            }
        };

        let obs_bounds = source.source_bounds;
        let roi = req.roi;
        let max_size = req.capture.max_size;
        let format = req.format;
        let quality = req.quality;
        let resize_filter = req.resize_filter.unwrap_or_default();
        let jpeg_subsampling = req.jpeg_subsampling.unwrap_or_default();
        let png_compression = req.png_compression.unwrap_or_default();
        let png_filter = req.png_filter.unwrap_or_default();
        let source_frame = Arc::clone(&source.source_frame);
        let known_opaque = desktop.captures_opaque_frames();
        let encode_fut = tokio::task::spawn_blocking(move || {
            let (mut raster, resolved_roi) = crate::frame::render_view_raster_cow_with_filter(
                source_frame.as_ref(),
                obs_bounds,
                roi,
                max_size,
                resize_filter,
                known_opaque,
            )
            .map_err(|e| ViewBuildError::Invalid(e.to_string()))?;
            let pointer_visible = cursor.visible && point_in_rect(resolved_roi, cursor.x, cursor.y);
            if pointer_visible && cursor_mode != CursorCompositionMode::Off {
                composite_overlay(raster.to_mut(), resolved_roi, &cursor, cursor_mode);
            }
            let dims = raster.dimensions();
            let pixel_hash = (format == cua_contract::ImageFormat::Png)
                .then(|| crate::frame::sampled_pixel_hash(&raster));
            let bytes = crate::frame::encode_image_view_with_options(
                &raster,
                format,
                quality,
                jpeg_subsampling,
                png_compression,
                png_filter,
            )
            .map_err(ViewBuildError::Encode)?;
            let cursor_kind = (cursor.visible && !cursor.kind.is_empty() && cursor.kind != "hidden")
                .then(|| cursor.kind.clone());
            Ok::<_, ViewBuildError>((
                bytes,
                dims,
                resolved_roi,
                pixel_hash,
                pointer_visible,
                cursor_kind,
            ))
        });

        let (accessibility, encode_res) = tokio::join!(ax_fut, encode_fut);
        let (
            image_bytes,
            delivered_size,
            resolved_roi,
            sampled_pixel_hash,
            pointer_visible,
            cursor_kind,
        ) = encode_res
            .map_err(|e| ViewBuildError::Encode(format!("view encode task aborted: {e}")))??;

        let mut meta = build_wire_observation_meta(
            source.observation_id,
            session_id,
            generation_id,
            execution_epoch,
            source.scene_revision,
            req.capture.monitor_id.clone(),
            source.source_bounds,
            source.source_raster_size,
            resolved_roi,
            delivered_size,
            format,
            source.monitors,
            source.active_window,
            source.pointer,
            source.source_digest,
            source.same_frame_zoom_available,
            source.derived_from_source,
            accessibility,
        );
        meta.sampled_pixel_hash = sampled_pixel_hash;
        Ok(CursorObservationView {
            meta,
            image: image_bytes,
            cursor_kind,
            pointer_visible,
            source_observation: None,
        })
    }

    /// Builds a fresh cursor-composited observation view from an existing observation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build_cursor_view_from_observation(
        desktop: &Arc<dyn DesktopBackend>,
        obs: Observation,
        req: &ObserveViewRequest,
        cursor_mode: CursorCompositionMode,
        cursor: CursorOverlay,
        session_id: String,
        generation_id: u64,
        execution_epoch: ExecutionEpoch,
        scene_revision: u64,
    ) -> Result<CursorObservationView, ViewBuildError> {
        let pool_slot = desktop.source_frame_pool().and_then(|pool| {
            let _ = pool.set_scene_revision(obs.observation_id, scene_revision);
            pool.get(obs.observation_id).ok()
        });
        let same_frame_zoom_available = pool_slot.is_some();
        let source_digest = pool_slot.as_ref().map(|slot| slot.source_digest);
        let source_frame = pool_slot
            .as_ref()
            .map(|slot| Arc::clone(&slot.frame))
            .unwrap_or_else(|| Arc::clone(&obs.frame));
        let source_raster_size = source_frame.dimensions();
        let scene_revision = pool_slot
            .as_ref()
            .map(|slot| slot.scene_revision)
            .filter(|rev| *rev != 0)
            .unwrap_or(scene_revision);
        let retained_obs = obs.clone();
        let source = CursorViewSource {
            observation_id: obs.observation_id,
            source_frame,
            source_bounds: obs.bounds,
            source_raster_size,
            monitors: obs.monitors,
            active_window: obs.active_window,
            pointer: obs.pointer,
            source_digest,
            same_frame_zoom_available,
            derived_from_source: false,
            scene_revision,
        };
        let mut view = render_cursor_view(
            desktop,
            source,
            req,
            cursor_mode,
            cursor,
            session_id,
            generation_id,
            execution_epoch,
            None,
        )
        .await?;
        view.source_observation = Some(retained_obs);
        Ok(view)
    }

    /// Builds a cursor-composited observation view from the request's `source_id`
    /// pool slot (same-frame derived view) or a fresh native capture.
    #[allow(clippy::too_many_arguments)]
    pub async fn build_observation_view_with_cursor(
        desktop: &Arc<dyn DesktopBackend>,
        req: &ObserveViewRequest,
        cursor_mode: CursorCompositionMode,
        cursor: CursorOverlay,
        session_id: String,
        generation_id: u64,
        execution_epoch: ExecutionEpoch,
        scene_revision: u64,
    ) -> Result<CursorObservationView, ViewBuildError> {
        if let Some(source_id) = req.source_id {
            let Some(pool) = desktop.source_frame_pool() else {
                return Err(ViewBuildError::StaleOrUnknown(source_id));
            };
            let slot = match pool.get(source_id) {
                Ok(slot) => slot,
                Err(crate::frame::SourceFrameError::Evicted { observation_id }) => {
                    return Err(ViewBuildError::Evicted(observation_id));
                }
                Err(crate::frame::SourceFrameError::UnknownObservation(id)) => {
                    return Err(ViewBuildError::StaleOrUnknown(id));
                }
                Err(err) => return Err(ViewBuildError::Invalid(err.to_string())),
            };
            let source_raster_size = slot.frame.dimensions();
            let scene_revision = if slot.scene_revision != 0 {
                slot.scene_revision
            } else {
                scene_revision
            };
            let source = CursorViewSource {
                observation_id: slot.observation_id,
                source_frame: Arc::clone(&slot.frame),
                source_bounds: slot.bounds,
                source_raster_size,
                monitors: slot.monitors.clone(),
                active_window: slot.active_window.clone(),
                pointer: None,
                source_digest: Some(slot.source_digest),
                same_frame_zoom_available: true,
                derived_from_source: true,
                scene_revision,
            };
            return render_cursor_view(
                desktop,
                source,
                req,
                cursor_mode,
                cursor,
                session_id,
                generation_id,
                execution_epoch,
                None,
            )
            .await;
        }
        if let Some((mw, mh)) = req.capture.max_size
            && (mw == 0 || mh == 0)
        {
            return Err(ViewBuildError::Invalid(format!(
                "max_size ({mw}, {mh}) requires positive width and height"
            )));
        }
        let capture = CaptureRequest {
            monitor_id: req.capture.monitor_id.clone(),
            max_size: None,
        };
        let obs = desktop.observe(capture).await.map_err(|err| match err {
            DesktopError::InvalidInput(msg) | DesktopError::Unavailable(msg) => {
                ViewBuildError::Invalid(msg)
            }
            other => ViewBuildError::Invalid(other.to_string()),
        })?;
        build_cursor_view_from_observation(
            desktop,
            obs,
            req,
            cursor_mode,
            cursor,
            session_id,
            generation_id,
            execution_epoch,
            scene_revision,
        )
        .await
    }

    // ------------------------------------------------------------------------
    // Adaptive settle evaluator (pure state machine, §3.3)
    // ------------------------------------------------------------------------

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct AdaptiveSettleConfig {
        pub stable_ms: u64,
        pub nochange_ms: u64,
        pub max_wait_ms: u64,
        pub sample_ms: u64,
    }

    impl Default for AdaptiveSettleConfig {
        fn default() -> Self {
            Self {
                stable_ms: 70,
                nochange_ms: 200,
                max_wait_ms: 400,
                sample_ms: 32,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct AdaptiveSettleDecision {
        pub settle: Option<SettleOutcome>,
        pub changed: bool,
        pub meaningful_change: bool,
        pub roi_changed: bool,
        pub window_changed: bool,
        pub samples: u32,
        pub elapsed_ms: u64,
    }

    pub struct AdaptiveSettleBaseline {
        pub signature: FrameSignature,
        pub frame: image::RgbaImage,
        pub bounds: Rect,
        pub window_id: Option<String>,
        pub window_title: Option<String>,
        pub target_roi: Option<Rect>,
    }

    /// Pure adaptive settle evaluator driven by synthetic timestamps and frames.
    pub struct AdaptiveSettleEvaluator {
        config: AdaptiveSettleConfig,
        baseline: AdaptiveSettleBaseline,
        prev_signature: Option<FrameSignature>,
        prev_frame: Option<image::RgbaImage>,
        prev_bounds: Rect,
        prev_window_id: Option<String>,
        prev_window_title: Option<String>,
        first_change_at: Option<u64>,
        last_change_at: Option<u64>,
        stable_samples: u32,
        samples: u32,
        changed: bool,
        meaningful_change: bool,
        roi_changed: bool,
        window_changed: bool,
        elapsed_ms: u64,
        outcome: Option<SettleOutcome>,
    }

    impl AdaptiveSettleEvaluator {
        pub fn new(config: AdaptiveSettleConfig, baseline: AdaptiveSettleBaseline) -> Self {
            let prev_bounds = baseline.bounds;
            Self {
                config,
                baseline,
                prev_signature: None,
                prev_frame: None,
                prev_bounds,
                prev_window_id: None,
                prev_window_title: None,
                first_change_at: None,
                last_change_at: None,
                stable_samples: 0,
                samples: 0,
                changed: false,
                meaningful_change: false,
                roi_changed: false,
                window_changed: false,
                elapsed_ms: 0,
                outcome: None,
            }
        }

        pub fn decision(&self) -> AdaptiveSettleDecision {
            AdaptiveSettleDecision {
                settle: self.outcome,
                changed: self.changed,
                meaningful_change: self.meaningful_change,
                roi_changed: self.roi_changed,
                window_changed: self.window_changed,
                samples: self.samples,
                elapsed_ms: self.elapsed_ms,
            }
        }

        fn window_diff(
            a_id: Option<&str>,
            a_title: Option<&str>,
            b_id: Option<&str>,
            b_title: Option<&str>,
        ) -> bool {
            match (a_id, b_id) {
                (Some(x), Some(y)) if x != y => true,
                _ => match (a_title, b_title) {
                    (Some(x), Some(y)) => x != y,
                    _ => false,
                },
            }
        }

        /// Compare one sample against the baseline and previous sample.
        #[allow(clippy::too_many_arguments)]
        pub fn on_sample(
            &mut self,
            elapsed_ms: u64,
            signature: FrameSignature,
            frame: image::RgbaImage,
            bounds: Rect,
            window_id: Option<&str>,
            window_title: Option<&str>,
        ) -> AdaptiveSettleDecision {
            if self.outcome.is_some() {
                return self.decision();
            }
            self.samples += 1;
            self.elapsed_ms = elapsed_ms;
            let geometry_ok = bounds == self.baseline.bounds
                && frame.dimensions() == self.baseline.frame.dimensions();
            if !geometry_ok {
                self.outcome = Some(SettleOutcome::Unknown);
                return self.decision();
            }

            let luma_before = frame_signature_luma_mad(&self.baseline.signature, &signature);
            let luma_candidate = luma_before > 0.004;
            let roi_cmp = self.baseline.target_roi.map(|roi| {
                compare_roi_pixels(
                    &self.baseline.frame,
                    self.baseline.bounds,
                    &frame,
                    bounds,
                    roi,
                )
            });
            let roi_meaningful = roi_cmp == Some(RoiComparison::MeaningfulChange);
            let full_color_meaningful = if self.baseline.target_roi.is_none() {
                compare_roi_pixels(
                    &self.baseline.frame,
                    self.baseline.bounds,
                    &frame,
                    bounds,
                    self.baseline.bounds,
                ) == RoiComparison::MeaningfulChange
            } else {
                false
            };
            let window_changed = Self::window_diff(
                self.baseline.window_id.as_deref(),
                self.baseline.window_title.as_deref(),
                window_id,
                window_title,
            );
            let relevant_vs_before = if self.baseline.target_roi.is_some() {
                roi_meaningful || window_changed
            } else {
                luma_candidate || window_changed || full_color_meaningful
            };
            let meaningful = relevant_vs_before;
            let changed = relevant_vs_before;
            self.changed = changed;
            self.meaningful_change = meaningful;
            self.roi_changed = roi_meaningful;
            self.window_changed = window_changed;

                let adjacent_quiet = if let (Some(prev_sig), Some(prev_frame)) =
                    (&self.prev_signature, &self.prev_frame)
                {
                    let window_adj_changed = Self::window_diff(
                        self.prev_window_id.as_deref(),
                        self.prev_window_title.as_deref(),
                        window_id,
                        window_title,
                    );
                    let target_quiet = if let Some(roi) = self.baseline.target_roi {
                        // Unrelated full-screen motion outside the target ROI is
                        // only corroborating evidence, never a settle blocker.
                        compare_roi_pixels(prev_frame, self.prev_bounds, &frame, bounds, roi)
                            != RoiComparison::MeaningfulChange
                    } else {
                        let luma_adj = frame_signature_luma_mad(prev_sig, &signature);
                        luma_adj <= 0.0015
                            && compare_roi_pixels(
                                prev_frame,
                                self.prev_bounds,
                                &frame,
                                bounds,
                                self.prev_bounds,
                            ) != RoiComparison::MeaningfulChange
                    };
                    target_quiet && !window_adj_changed
                } else {
                    true
                };

            if relevant_vs_before && self.first_change_at.is_none() {
                self.first_change_at = Some(elapsed_ms);
                self.last_change_at = Some(elapsed_ms);
            } else if self.first_change_at.is_some() && !adjacent_quiet {
                self.last_change_at = Some(elapsed_ms);
            }

            if self.prev_signature.is_some() {
                if adjacent_quiet {
                    self.stable_samples = self.stable_samples.saturating_add(1);
                } else {
                    self.stable_samples = 1;
                }
            } else {
                self.stable_samples = 1;
            }

            let settle = if relevant_vs_before {
                let stable = self
                    .first_change_at
                    .zip(self.last_change_at)
                    .is_some_and(|(first, last)| {
                        elapsed_ms.saturating_sub(first) >= self.config.stable_ms
                            && elapsed_ms.saturating_sub(last) >= self.config.stable_ms
                    });
                if stable && self.stable_samples >= 2 && adjacent_quiet {
                    Some(SettleOutcome::Stable)
                } else if elapsed_ms >= self.config.max_wait_ms {
                    Some(SettleOutcome::Animating)
                } else {
                    None
                }
            } else if elapsed_ms >= self.config.nochange_ms && adjacent_quiet {
                Some(SettleOutcome::NoChange)
            } else if elapsed_ms >= self.config.max_wait_ms {
                Some(SettleOutcome::Animating)
            } else {
                None
            };
            self.outcome = settle;

            self.prev_signature = Some(signature);
            self.prev_frame = Some(frame);
            self.prev_bounds = bounds;
            self.prev_window_id = window_id.map(str::to_owned);
            self.prev_window_title = window_title.map(str::to_owned);
            self.decision()
        }

        pub fn on_capture_failure(&mut self, elapsed_ms: u64) -> AdaptiveSettleDecision {
            if self.outcome.is_none() {
                self.outcome = Some(SettleOutcome::Unknown);
                self.elapsed_ms = elapsed_ms;
            }
            self.decision()
        }

        /// Runs out the wait budget without further samples when `sample_ms == 0`.
        pub fn finish_without_more_samples(&mut self, elapsed_ms: u64) -> AdaptiveSettleDecision {
            if self.outcome.is_none() {
                self.elapsed_ms = elapsed_ms;
                self.outcome = Some(if self.meaningful_change {
                    SettleOutcome::Animating
                } else {
                    SettleOutcome::NoChange
                });
            }
            self.decision()
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct FinalRawFrameDiff {
        geometry_ok: bool,
        roi_changed: bool,
        full_changed: bool,
        window_changed: bool,
    }

    /// Computes regional (`roi_changed`), full-frame (`full_changed`), and window
    /// identity/title (`window_changed`) diffs on the exact authoritative raw
    /// frame that will be encoded for the model (BEFORE cursor overlay).
    fn diff_final_raw_frame(
        baseline: &AdaptiveSettleBaseline,
        final_obs: &Observation,
    ) -> FinalRawFrameDiff {
        let window_changed = AdaptiveSettleEvaluator::window_diff(
            baseline.window_id.as_deref(),
            baseline.window_title.as_deref(),
            final_obs.active_window.as_ref().map(|w| w.id.as_str()),
            final_obs.active_window.as_ref().map(|w| w.title.as_str()),
        );
        let geometry_ok = final_obs.bounds == baseline.bounds
            && final_obs.frame.dimensions() == baseline.frame.dimensions();
        if !geometry_ok {
            return FinalRawFrameDiff {
                geometry_ok: false,
                roi_changed: false,
                full_changed: false,
                window_changed,
            };
        }
        let roi_changed = baseline.target_roi.is_some_and(|roi| {
            compare_roi_pixels(
                &baseline.frame,
                baseline.bounds,
                final_obs.frame.as_ref(),
                final_obs.bounds,
                roi,
            ) == RoiComparison::MeaningfulChange
        });
        let full_changed = if roi_changed {
            true
        } else {
            let final_sig = FrameSignature::new(final_obs.frame.as_ref());
            let luma_changed = frame_signature_luma_mad(&baseline.signature, &final_sig) > 0.004;
            luma_changed
                || compare_roi_pixels(
                    &baseline.frame,
                    baseline.bounds,
                    final_obs.frame.as_ref(),
                    final_obs.bounds,
                    baseline.bounds,
                ) == RoiComparison::MeaningfulChange
        };
        FinalRawFrameDiff {
            geometry_ok: true,
            roi_changed,
            full_changed,
            window_changed,
        }
    }

    // ------------------------------------------------------------------------
    // WaitSettle server-side sampling
    // ------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn wait_settle_view(
        desktop: &Arc<dyn DesktopBackend>,
        before_observation_id: u64,
        target_roi: Option<Rect>,
        stable_ms: u64,
        nochange_ms: u64,
        max_wait_ms: u64,
        sample_ms: u64,
        observe: &ObserveViewRequest,
        cursor_mode: CursorCompositionMode,
        platform: bool,
        ctx: &DirectContext,
        cancel: CancellationToken,
    ) -> Result<(DesktopDirectResponse, Option<Observation>), super::super::ControlError> {
        let capture = CaptureRequest {
            monitor_id: observe.capture.monitor_id.clone(),
            max_size: None,
        };
        let before_slot = desktop
            .source_frame_pool()
            .and_then(|pool| pool.get(before_observation_id).ok());

        if let Some(before) = before_slot {
            let baseline = AdaptiveSettleBaseline {
                signature: FrameSignature::new(before.frame.as_ref()),
                frame: before.frame.as_ref().clone(),
                bounds: before.bounds,
                window_id: before.active_window.as_ref().map(|w| w.id.clone()),
                window_title: before.active_window.as_ref().map(|w| w.title.clone()),
                target_roi,
            };

            if max_wait_ms == 0 {
                if cancel.is_cancelled() {
                    return Err(DesktopError::Cancelled.into());
                }
                let final_obs = tokio::select! {
                    res = desktop.observe(capture) => res?,
                    _ = cancel.cancelled() => return Err(DesktopError::Cancelled.into()),
                };
                let diff = diff_final_raw_frame(&baseline, &final_obs);
                let changed = diff.roi_changed || diff.full_changed || diff.window_changed;
                let meaningful_change = changed;
                let settle = if !diff.geometry_ok || changed {
                    SettleOutcome::Unknown
                } else {
                    SettleOutcome::NoChange
                };
                let cursor = cursor_overlay_for_host(platform);
                let view = build_cursor_view_from_observation(
                    desktop,
                    final_obs,
                    observe,
                    cursor_mode,
                    cursor,
                    ctx.session_id.clone(),
                    ctx.generation_id,
                    ctx.execution_epoch,
                    ctx.scene_revision,
                )
                .await
                .map_err(view_error_to_control)?;
                return Ok((
                    DesktopDirectResponse::SettledObservation {
                        settle,
                        changed,
                        meaningful_change,
                        roi_changed: diff.roi_changed,
                        full_changed: diff.geometry_ok.then_some(diff.full_changed),
                        window_changed: diff.window_changed,
                        samples: 1,
                        elapsed_ms: 0,
                        meta: view.meta,
                        image: view.image,
                        cursor_kind: view.cursor_kind,
                        pointer_visible: view.pointer_visible,
                    },
                    view.source_observation,
                ));
            }

            let config = AdaptiveSettleConfig {
                stable_ms,
                nochange_ms,
                max_wait_ms,
                sample_ms,
            };
            let mut evaluator = AdaptiveSettleEvaluator::new(config, baseline);
            let started = tokio::time::Instant::now();
            let interval = Duration::from_millis(sample_ms.clamp(1, 1000));
            let decision = loop {
                if cancel.is_cancelled() {
                    return Err(DesktopError::Cancelled.into());
                }
                let next_sample = tokio::time::Instant::now() + interval;
                let sample = tokio::select! {
                    res = desktop.observe_passive(capture.clone()) => res,
                    _ = cancel.cancelled() => return Err(DesktopError::Cancelled.into()),
                };
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let decision = match sample {
                    Ok(obs) => {
                        let sig = FrameSignature::new(obs.frame.as_ref());
                        let window = obs.active_window.as_ref();
                        evaluator.on_sample(
                            elapsed,
                            sig,
                            Arc::unwrap_or_clone(obs.frame),
                            obs.bounds,
                            window.map(|w| w.id.as_str()),
                            window.map(|w| w.title.as_str()),
                        )
                    }
                    Err(_) => evaluator.on_capture_failure(elapsed),
                };
                if decision.settle.is_some() {
                    break decision;
                }
                if sample_ms == 0 {
                    let wait_ms = nochange_ms
                        .min(max_wait_ms)
                        .saturating_sub(elapsed)
                        .max(1);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                        _ = cancel.cancelled() => return Err(DesktopError::Cancelled.into()),
                    }
                    let done = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    break evaluator.finish_without_more_samples(done);
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(next_sample) => {}
                    _ = cancel.cancelled() => return Err(DesktopError::Cancelled.into()),
                }
            };

            if cancel.is_cancelled() {
                return Err(DesktopError::Cancelled.into());
            }
            // One authoritative final capture retains a clean raw frame in the
            // pool and is the only frame encoded for delivery. Compute regional,
            // full-frame, and window diffs directly on THIS pre-cursor raw frame
            // so the verdict never disagrees with the delivered image.
            let final_obs = tokio::select! {
                res = desktop.observe(capture) => res?,
                _ = cancel.cancelled() => return Err(DesktopError::Cancelled.into()),
            };
            let final_diff = diff_final_raw_frame(&evaluator.baseline, &final_obs);
            let changed = final_diff.roi_changed || final_diff.full_changed || final_diff.window_changed;
            let meaningful_change = changed;
            let settle = if !final_diff.geometry_ok {
                SettleOutcome::Unknown
            } else {
                match decision.settle.unwrap_or(SettleOutcome::Unknown) {
                    SettleOutcome::NoChange if changed => SettleOutcome::Unknown,
                    other => other,
                }
            };
            let final_elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let cursor = cursor_overlay_for_host(platform);
            let view = build_cursor_view_from_observation(
                desktop,
                final_obs,
                observe,
                cursor_mode,
                cursor,
                ctx.session_id.clone(),
                ctx.generation_id,
                ctx.execution_epoch,
                ctx.scene_revision,
            )
            .await
            .map_err(view_error_to_control)?;
            return Ok((
                DesktopDirectResponse::SettledObservation {
                    settle,
                    changed,
                    meaningful_change,
                    roi_changed: final_diff.roi_changed,
                    full_changed: final_diff.geometry_ok.then_some(final_diff.full_changed),
                    window_changed: final_diff.window_changed,
                    samples: decision.samples,
                    elapsed_ms: final_elapsed,
                    meta: view.meta,
                    image: view.image,
                    cursor_kind: view.cursor_kind,
                    pointer_visible: view.pointer_visible,
                },
                view.source_observation,
            ));
        }

        // Missing or evicted `before_observation_id`: single fresh capture, Unknown.
        if cancel.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        let final_obs = tokio::select! {
            res = desktop.observe(capture) => res?,
            _ = cancel.cancelled() => return Err(DesktopError::Cancelled.into()),
        };
        let cursor = cursor_overlay_for_host(platform);
        let view = build_cursor_view_from_observation(
            desktop,
            final_obs,
            observe,
            cursor_mode,
            cursor,
            ctx.session_id.clone(),
            ctx.generation_id,
            ctx.execution_epoch,
            ctx.scene_revision,
        )
        .await
        .map_err(view_error_to_control)?;
        Ok((
            DesktopDirectResponse::SettledObservation {
                settle: SettleOutcome::Unknown,
                changed: false,
                meaningful_change: false,
                roi_changed: false,
                full_changed: None,
                window_changed: false,
                samples: 1,
                elapsed_ms: 0,
                meta: view.meta,
                image: view.image,
                cursor_kind: view.cursor_kind,
                pointer_visible: view.pointer_visible,
            },
            view.source_observation,
        ))
    }

    // ------------------------------------------------------------------------
    // Backend-hosted window helpers (FakeDesktop / non-Windows trait host)
    // ------------------------------------------------------------------------

    async fn backend_list_windows(
        desktop: &Arc<dyn DesktopBackend>,
        query: Option<&str>,
    ) -> DesktopDirectOutcome {
        let candidates = match desktop.list_windows().await {
            Ok(Some(candidates)) => candidates,
            Ok(None) => {
                return direct_error(
                    "window",
                    "desktop_unavailable",
                    "This desktop backend does not support window enumeration",
                    None,
                    Vec::new(),
                );
            }
            Err(error) => {
                return direct_error(
                    "window",
                    "backend_error",
                    format!("Window enumeration failed: {error}"),
                    None,
                    Vec::new(),
                );
            }
        };
        let topology = desktop.display_topology().await.ok();
        let monitor_id = topology
            .as_ref()
            .and_then(|topo| {
                topo.monitors
                    .iter()
                    .find(|m| m.primary)
                    .or_else(|| topo.monitors.first())
                    .map(|m| m.id.clone())
            })
            .unwrap_or_default();
        let bounds = topology
            .as_ref()
            .map(|topo| topo.bounds)
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            });
        let needle = query
            .map(|q| q.trim().to_lowercase())
            .filter(|q| !q.is_empty());
        let windows: Vec<DirectWindowInfo> = candidates
            .into_iter()
            .filter(|candidate| {
                let Some(needle) = &needle else {
                    return true;
                };
                let haystack = format!(
                    "{} {} {} {}",
                    candidate.title,
                    candidate.id,
                    candidate.app.as_deref().unwrap_or(""),
                    candidate.class.as_deref().unwrap_or("")
                )
                .to_lowercase();
                haystack.contains(needle)
            })
            .map(|candidate| DirectWindowInfo {
                id: candidate.id,
                app: candidate
                    .app
                    .clone()
                    .or_else(|| candidate.class.clone())
                    .unwrap_or_default(),
                title: candidate.title,
                state: "normal".into(),
                monitor_id: monitor_id.clone(),
                bounds,
            })
            .collect();
        let foreground = match desktop.foreground_window_id_hint() {
            Some(hint) if !hint.is_empty() => Some(hint),
            _ => desktop
                .observe_passive(CaptureRequest::default())
                .await
                .ok()
                .and_then(|obs| obs.active_window.map(|w| w.id)),
        };
        DesktopDirectOutcome {
            ok: true,
            route: "window".into(),
            state: "executed".into(),
            executed: 0,
            effect: "unverifiable".into(),
            settle: SettleOutcome::NotApplicable,
            windows,
            foreground,
            ..Default::default()
        }
    }

    async fn backend_focus_window(
        desktop: &Arc<dyn DesktopBackend>,
        window: &str,
        cancel: CancellationToken,
    ) -> DesktopDirectOutcome {
        if cancel.is_cancelled() {
            return interrupted_outcome("window", 0);
        }
        let candidates = match desktop.list_windows().await {
            Ok(Some(candidates)) => candidates,
            Ok(None) => {
                return direct_error(
                    "window",
                    "desktop_unavailable",
                    "This desktop backend does not support window enumeration",
                    None,
                    Vec::new(),
                );
            }
            Err(error) => {
                return direct_error(
                    "window",
                    "backend_error",
                    format!("Window enumeration failed: {error}"),
                    None,
                    Vec::new(),
                );
            }
        };
        let previous_id = match desktop.foreground_window_id_hint() {
            Some(hint) if !hint.is_empty() => Some(hint),
            _ => desktop
                .observe_passive(CaptureRequest::default())
                .await
                .ok()
                .and_then(|obs| obs.active_window.map(|w| w.id)),
        };
        let resolved = match crate::desktop::focus::pick_focus_window(&candidates, window) {
            crate::desktop::focus::FocusMatch::Unique(candidate) => candidate.id.clone(),
            crate::desktop::focus::FocusMatch::Ambiguous(matches) => {
                let ids: Vec<String> = matches.iter().map(|c| c.id.clone()).collect();
                return direct_error(
                    "window",
                    "ambiguous_window",
                    format!(
                        "Multiple windows match \"{}\": {}. Pass a more exact window title or ID.",
                        window.trim(),
                        ids.join(", ")
                    ),
                    Some("window"),
                    ids,
                );
            }
            crate::desktop::focus::FocusMatch::None => {
                return direct_error(
                    "window",
                    "window_not_found",
                    format!("No open window matches \"{}\"", window.trim()),
                    Some("window"),
                    Vec::new(),
                );
            }
        };
        let placeholder_window = DirectWindowInfo {
            id: resolved.clone(),
            app: String::new(),
            title: String::new(),
            state: "unknown".into(),
            monitor_id: String::new(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
        };
        if previous_id.as_deref() == Some(resolved.as_str()) {
            let mut outcome = outcome_base("window", "executed", 0, "confirmed");
            outcome.ok = true;
            outcome.previous_id = previous_id;
            outcome.window = Some(placeholder_window);
            outcome
                .evidence
                .push(evidence("window_focus", "target already foreground"));
            return outcome;
        }
        let focus = tokio::select! {
            res = desktop.focus_window_by_id(&resolved) => res,
            _ = cancel.cancelled() => return interrupted_outcome("window", 1),
        };
        match focus {
            Ok(true) => {
                let hint = match desktop.foreground_window_id_hint() {
                    Some(hint) if !hint.is_empty() => Some(hint),
                    _ => desktop
                        .observe_passive(CaptureRequest::default())
                        .await
                        .ok()
                        .and_then(|obs| obs.active_window.map(|w| w.id)),
                };
                let confirmed = hint.as_deref() == Some(resolved.as_str());
                let mut outcome = outcome_base(
                    "window",
                    "executed",
                    1,
                    if confirmed { "confirmed" } else { "unverifiable" },
                );
                outcome.ok = confirmed;
                outcome.previous_id = previous_id;
                outcome.window = Some(placeholder_window);
                outcome.evidence.push(evidence(
                    "window_focus",
                    if confirmed {
                        "backend reported focus and foreground identity matched"
                    } else {
                        "backend accepted focus; foreground identity hint unavailable"
                    },
                ));
                if !confirmed {
                    outcome.error = Some(DirectActionError {
                        code: "focus_not_confirmed".into(),
                        hint: "Backend accepted focus but the active window could not be verified."
                            .into(),
                        field: None,
                        failed_index: None,
                        candidates: Vec::new(),
                    });
                }
                outcome
            }
            Ok(false) => direct_error(
                "window",
                "desktop_unavailable",
                "This desktop backend cannot activate windows directly by ID",
                Some("window"),
                Vec::new(),
            ),
            Err(DesktopError::Cancelled) => interrupted_outcome("window", 1),
            Err(error) => direct_error(
                "window",
                "backend_error",
                format!("focus_window failed: {error}"),
                None,
                Vec::new(),
            ),
        }
    }

    // ------------------------------------------------------------------------
    // OpenUrl (native launcher, never shell-interpolated)
    // ------------------------------------------------------------------------

    async fn direct_open_url(url: &str, cancel: &CancellationToken) -> DesktopDirectOutcome {
        if cancel.is_cancelled() {
            return interrupted_outcome("shell", 0);
        }
        let parsed = match url::Url::parse(url.trim()) {
            Ok(parsed)
                if matches!(parsed.scheme(), "http" | "https")
                    && parsed.has_host()
                    && !url.contains(char::is_control)
                    && !url.trim().starts_with('-') =>
            {
                parsed
            }
            _ => {
                return direct_error(
                    "shell",
                    "invalid_url",
                    "Expected an http:// or https:// URL with a host",
                    Some("url"),
                    Vec::new(),
                );
            }
        };
        let host = parsed.host_str().unwrap_or_default().to_owned();
        let launch = tokio::select! {
            res = super::super::native::launch("open_url", parsed.as_str()) => res,
            _ = cancel.cancelled() => return interrupted_outcome("shell", 0),
        };
        match launch {
            Ok(()) => {
                let mut outcome = outcome_base("shell", "executed", 1, "unverifiable");
                outcome.ok = true;
                outcome.host = Some(host.clone());
                outcome.evidence.push(evidence(
                    "shell_accepted",
                    format!("default browser accepted URL host {host}"),
                ));
                outcome
            }
            Err(error) => direct_error(
                "shell",
                "open_url_failed",
                format!("Could not open URL: {error}"),
                Some("url"),
                Vec::new(),
            ),
        }
    }

    // ------------------------------------------------------------------------
    // Dispatch
    // ------------------------------------------------------------------------

    pub async fn execute_desktop_direct(
        desktop: &Arc<dyn DesktopBackend>,
        host: &DirectHost,
        request: DesktopDirect,
        ctx: &DirectContext,
        cancel: CancellationToken,
    ) -> Result<(DesktopDirectResponse, Option<Observation>), super::super::ControlError> {
        let route = direct_route(&request);
        if direct_is_mutating(&request) {
            if cancel.is_cancelled() {
                return Ok((
                    DesktopDirectResponse::Outcome(interrupted_outcome(route, 0)),
                    None,
                ));
            }
            match ctx.execution_mode {
                crate::control::ExecutionMode::Guide => {
                    return Ok((
                        DesktopDirectResponse::Outcome(guide_refused_outcome(route)),
                        None,
                    ));
                }
                crate::control::ExecutionMode::DryRun => {
                    return Ok((
                        DesktopDirectResponse::Outcome(dry_run_outcome(route)),
                        None,
                    ));
                }
                crate::control::ExecutionMode::StepConfirm => {
                    return Ok((
                        DesktopDirectResponse::Outcome(step_confirm_refused_outcome(route)),
                        None,
                    ));
                }
                crate::control::ExecutionMode::Standard => {}
            }
        } else if cancel.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }

        let platform = host.is_platform();
        match request {
            DesktopDirect::ObserveView {
                request,
                cursor_mode,
            } => {
                // A derived view of a historical source frame must never paint
                // the current live cursor onto pixels from an earlier moment.
                let (cursor, cursor_mode) = if request.source_id.is_some() {
                    (CursorOverlay::hidden(), CursorCompositionMode::Off)
                } else {
                    (cursor_overlay_for_host(platform), cursor_mode)
                };
                let view = build_observation_view_with_cursor(
                    desktop,
                    &request,
                    cursor_mode,
                    cursor,
                    ctx.session_id.clone(),
                    ctx.generation_id,
                    ctx.execution_epoch,
                    ctx.scene_revision,
                )
                .await
                .map_err(view_error_to_control)?;
                return Ok((
                    DesktopDirectResponse::ObservationView {
                        meta: view.meta,
                        image: view.image,
                        cursor_kind: view.cursor_kind,
                        pointer_visible: view.pointer_visible,
                    },
                    view.source_observation,
                ));
            }
            DesktopDirect::WaitSettle {
                before_observation_id,
                target_roi,
                stable_ms,
                nochange_ms,
                max_wait_ms,
                sample_ms,
                observe,
                cursor_mode,
            } => {
                return wait_settle_view(
                    desktop,
                    before_observation_id,
                    target_roi,
                    stable_ms,
                    nochange_ms,
                    max_wait_ms,
                    sample_ms,
                    &observe,
                    cursor_mode,
                    platform,
                    ctx,
                    cancel,
                )
                .await;
            }
            other => execute_desktop_direct_outcome(desktop, host, other, ctx, cancel)
                .await
                .map(|response| (response, None)),
        }
    }

    async fn execute_desktop_direct_outcome(
        desktop: &Arc<dyn DesktopBackend>,
        host: &DirectHost,
        request: DesktopDirect,
        ctx: &DirectContext,
        cancel: CancellationToken,
    ) -> Result<DesktopDirectResponse, super::super::ControlError> {
        let platform = host.is_platform();
        match request {
            DesktopDirect::ListWindows { query } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        crate::desktop::win32::focus::direct_list_windows(query.as_deref()).await
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        backend_list_windows(desktop, query.as_deref()).await
                    }
                } else {
                    backend_list_windows(desktop, query.as_deref()).await
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::FocusWindow { window } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        crate::desktop::win32::focus::direct_focus_window(&window, cancel).await
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        backend_focus_window(desktop, &window, cancel).await
                    }
                } else {
                    backend_focus_window(desktop, &window, cancel).await
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::SetWindowState { window, state } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        crate::desktop::win32::focus::direct_set_window_state(&window, state, cancel)
                            .await
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = (window, state, cancel);
                        unsupported_backend_outcome("window", "set_window_state")
                    }
                } else {
                    unsupported_backend_outcome("window", "set_window_state")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::SetWindowBounds {
                window,
                monitor_id,
                x,
                y,
                width,
                height,
            } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        crate::desktop::win32::focus::direct_set_window_bounds(
                            &window,
                            monitor_id.as_deref(),
                            x,
                            y,
                            width,
                            height,
                            cancel,
                        )
                        .await
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = (window, monitor_id, x, y, width, height, cancel);
                        unsupported_backend_outcome("window", "set_window_bounds")
                    }
                } else {
                    unsupported_backend_outcome("window", "set_window_bounds")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::LaunchApp {
                app,
                wait_budget_ms,
                poll_interval_ms,
            } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        crate::desktop::win32::focus::direct_launch_app(
                            &app,
                            wait_budget_ms,
                            poll_interval_ms,
                            cancel,
                        )
                        .await
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = (app, wait_budget_ms, poll_interval_ms, cancel);
                        unsupported_backend_outcome("shell", "launch_app")
                    }
                } else {
                    unsupported_backend_outcome("shell", "launch_app")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::OpenUrl { url } => {
                let outcome = if platform {
                    direct_open_url(&url, &cancel).await
                } else {
                    unsupported_backend_outcome("shell", "open_url")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::Press { element } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        if cancel.is_cancelled() {
                            direct_error(
                                "accessibility",
                                "cancelled",
                                "Direct action was cancelled before dispatch; nothing was executed",
                                None,
                                Vec::new(),
                            )
                        } else {
                            let scope = crate::desktop::win32::a11y_host::ExecutionScope {
                                session_id: ctx.session_id.clone(),
                                generation_id: ctx.generation_id,
                                execution_epoch: ctx.execution_epoch,
                                observation_id: ctx.valid_observation_id,
                            };
                            let mut outcome = crate::desktop::win32::a11y_host::press_element(
                                &element,
                                scope,
                                cancel.clone(),
                            )
                            .await;
                            if cancel.is_cancelled() && outcome.state == "executed" {
                                outcome = interrupted_outcome(
                                    "accessibility",
                                    if outcome.executed > 0 { 1 } else { 0 },
                                );
                            }
                            outcome
                        }
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = (element, ctx, cancel);
                        unsupported_backend_outcome("accessibility", "ui_press")
                    }
                } else {
                    unsupported_backend_outcome("accessibility", "ui_press")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::Set { element, value } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        if cancel.is_cancelled() {
                            direct_error(
                                "accessibility",
                                "cancelled",
                                "Direct action was cancelled before dispatch; nothing was executed",
                                None,
                                Vec::new(),
                            )
                        } else {
                            let scope = crate::desktop::win32::a11y_host::ExecutionScope {
                                session_id: ctx.session_id.clone(),
                                generation_id: ctx.generation_id,
                                execution_epoch: ctx.execution_epoch,
                                observation_id: ctx.valid_observation_id,
                            };
                            let mut outcome = crate::desktop::win32::a11y_host::set_element(
                                &element,
                                &value,
                                scope,
                                cancel.clone(),
                            )
                            .await;
                            if cancel.is_cancelled() && outcome.state == "executed" {
                                outcome = interrupted_outcome(
                                    "accessibility",
                                    if outcome.executed > 0 { 1 } else { 0 },
                                );
                            }
                            outcome
                        }
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = (element, value, ctx, cancel);
                        unsupported_backend_outcome("accessibility", "ui_set")
                    }
                } else {
                    unsupported_backend_outcome("accessibility", "ui_set")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::Focus { element } => {
                let outcome = if platform {
                    #[cfg(target_os = "windows")]
                    {
                        if cancel.is_cancelled() {
                            direct_error(
                                "accessibility",
                                "cancelled",
                                "Direct action was cancelled before dispatch; nothing was executed",
                                None,
                                Vec::new(),
                            )
                        } else {
                            let scope = crate::desktop::win32::a11y_host::ExecutionScope {
                                session_id: ctx.session_id.clone(),
                                generation_id: ctx.generation_id,
                                execution_epoch: ctx.execution_epoch,
                                observation_id: ctx.valid_observation_id,
                            };
                            let mut outcome = crate::desktop::win32::a11y_host::focus_element(
                                &element,
                                scope,
                                cancel.clone(),
                            )
                            .await;
                            if cancel.is_cancelled() && outcome.state == "executed" {
                                outcome = interrupted_outcome(
                                    "accessibility",
                                    if outcome.executed > 0 { 1 } else { 0 },
                                );
                            }
                            outcome
                        }
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = (element, ctx, cancel);
                        unsupported_backend_outcome("accessibility", "ui_focus")
                    }
                } else {
                    unsupported_backend_outcome("accessibility", "ui_focus")
                };
                Ok(DesktopDirectResponse::Outcome(outcome))
            }
            DesktopDirect::ObserveView { .. } | DesktopDirect::WaitSettle { .. } => {
                unreachable!("observation direct variants are handled before outcome dispatch")
            }
        }
    }
}

#[cfg(feature = "byok")]
pub use direct::*;

#[cfg(test)]
mod f1_batch_limit_tests {
    use super::*;

    #[test]
    fn f1_effective_max_batch_steps_allows_65_and_128_and_rejects_129() {
        assert_eq!(EFFECTIVE_MAX_BATCH_STEPS, 128);
        let mk_steps = |n: usize| -> Vec<CoreAction> {
            (0..n)
                .map(|_| CoreAction::Move {
                    target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                })
                .collect()
        };
        assert_eq!(
            validate_batch(&mk_steps(65), 1, HeldInputs::default())
                .expect("65 steps allowed")
                .len(),
            65
        );
        assert_eq!(
            validate_batch(&mk_steps(128), 1, HeldInputs::default())
                .expect("128 steps allowed")
                .len(),
            128
        );
        assert!(
            matches!(
                validate_batch(&mk_steps(129), 1, HeldInputs::default()),
                Err(BatchValidationFailure::Envelope(_))
            ),
            "129 steps must be rejected"
        );
    }
}
